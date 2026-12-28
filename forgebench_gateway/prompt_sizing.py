"""Estimate request size for admission and budget reservations."""

import json
import math
from dataclasses import dataclass, replace
from typing import Any, Callable, Optional, TypeVar

from .gateway_core import media_sizing
from .gateway_core.tokens import (
    ASCII_CHARS_PER_TOKEN, NonAsciiCache, estimate_tokens, estimate_tokens_and_bytes, json_tokens_and_ascii_size,
    render_json, repeated_json_size, repeated_key,
)

Dims = media_sizing.Dims


# Flat per-part token estimate used ONLY for the PRE-CALL budget reservation
# (usage_from_messages) — the gateway's reported usage always wins post-call.
# Providers disagree on how an inline image/file is tokenized, so this is a
# deliberately coarse guess whose only job is to stop the budget gate reserving
# ~0 for a multimodal call.
_IMAGE_PART_TOKEN_ESTIMATE = 1500


def _file_part_token_estimate(part: dict[str, Any]) -> int:
    """Coarse token estimate for a ``file`` content part, from its decoded byte
    size (~4 bytes/token) when it carries an inline base64 payload."""
    file = part.get("file")
    file_data = file.get("file_data") if isinstance(file, dict) else None
    if not isinstance(file_data, str):
        return _IMAGE_PART_TOKEN_ESTIMATE
    b64_payload = file_data.split(",", 1)[-1]
    approx_bytes = (len(b64_payload) * 3) // 4
    return max(1, approx_bytes // 4)


def _attachment_usage(part_type: Any, part: dict[str, Any]) -> int:
    if part_type == "image_url":
        return _IMAGE_PART_TOKEN_ESTIMATE
    if part_type == "file":
        return _file_part_token_estimate(part)
    return 0


def _assistant_history(part: dict[str, Any]) -> tuple[str, str] | None:
    """Separate readable history from opaque bytes used only for the ceiling."""
    kind = part.get("type")
    if kind == "refusal":
        text, opaque = part.get("refusal"), ""
    elif kind == "thinking":
        text, opaque = part.get("thinking"), part.get("signature")
        if opaque is None:
            opaque = ""
    elif kind == "redacted_thinking":
        text, opaque = "", part.get("data")
    else:
        return None
    if isinstance(text, str) and isinstance(opaque, str):
        return text, opaque
    return None


def usage_from_messages(messages: list[dict[str, Any]]) -> int:
    """Estimate prompt tokens across an OpenAI-style message list.

    ``image_url``/``file`` parts get a flat/size-based estimate rather than
    contributing 0 — otherwise the PRE-CALL budget reservation is blind to
    attachments (the real cost is still corrected post-call from the gateway's
    reported usage; this only affects reservation tightness).
    """
    text_size = _text_sizer(estimate_tokens)
    total = 0
    for m in messages:
        content = m.get("content")
        if isinstance(content, str):
            total += text_size(content)
        elif isinstance(content, list):  # multimodal content parts
            for part in content:
                if not isinstance(part, dict):
                    continue
                part_type = part.get("type")
                if part_type == "text" and isinstance(part.get("text"), str):
                    total += text_size(part["text"])
                elif (history := _assistant_history(part)) is not None:
                    total += text_size(history[0])
                else:
                    total += _attachment_usage(part_type, part)
    return total


# Reservation tier choice must never fall below what settlement will bill for the same
# prompt, but the pre-call prompt size uses estimates for text, tool schemas and attachments.
# ``prompt_bound`` also computes the
# estimate's HARD ceiling: a token covers at least one UTF-8 byte of text in every tokenizer, so
# tokens <= bytes. Attachments are bounded per provider from its DOCUMENTED per-image maximum
# (``media_sizing.image_token_bound``), PDFs and audio from their page count / duration (parsed from the inline
# bytes) or else the provider's documented per-request maximum; only parts with no documented bound
# (other files, video, PDFs/audio on a provider that publishes no per-page / per-second bound,
# images on a provider with no published cap) stay unbounded (math.inf -> the highest tier the
# model has). The overheads cover chat-template/special tokens and (only when the request has
# tools) the system prompt providers inject for them.
_PER_MESSAGE_OVERHEAD_TOKENS = 32
_TOOLS_OVERHEAD_TOKENS = 1024


@dataclass(frozen=True)
class PromptBound:
    """Ceiling on the real prompt tokens of one request, resolved per candidate model (an alias
    chain can mix providers whose attachment tokenizers differ): ``for_model(alias)``.

    ``image_dims`` has one entry per image (None = not an inline image we could measure);
    ``pdf_pages`` / ``audio_seconds`` one per inline PDF / audio part (None = size unknown, so the
    provider's documented per-request maximum applies)."""

    text: float
    images: int = 0
    low_detail_images: int = 0
    unbounded: bool = False  # an attachment no provider documents a bound for
    cache_writes: bool = False  # request carries cache_control: writes may bill above the input rate
    image_dims: tuple[Dims, ...] = ()
    pdf_pages: tuple[Optional[int], ...] = ()
    audio_seconds: tuple[Optional[float], ...] = ()
    # Estimated input audio tokens (part of the request's estimated prompt tokens), and whether the
    # reply is spoken (every completion token assumed audio): priced at the model's audio rates.
    audio_tokens: int = 0
    audio_out: bool = False
    extra_text_tokens: int = 0

    def _images(self, model: Optional[str], *, context_window: Optional[int] = None) -> float:
        return media_sizing.image_tokens_bound(
            model, self.images, self.low_detail_images, self.image_dims, context_window,
        )

    def for_model(self, model: Optional[str], *, context_window: Optional[int] = None) -> float:
        """Resolve the ceiling for a provider, with optional Claude context-window evidence."""
        if self.unbounded:
            return math.inf
        if not (self.images or self.pdf_pages or self.audio_seconds):
            return self.text
        return (
            self.text
            + self._images(model, context_window=context_window)
            + media_sizing.pdf_tokens_bound(model, self.pdf_pages, context_window)
            + media_sizing.audio_tokens_bound(model, self.audio_seconds)
        )


def has_cache_control(*parts: Any) -> bool:
    """True when a ``cache_control`` key appears anywhere in the request (explicit prompt caching:
    Anthropic / OpenRouter), i.e. the call may bill cache WRITES above the input rate."""
    stack = list(parts)
    while stack:
        node = stack.pop()
        if type(node) is str:
            continue
        if isinstance(node, dict):
            if "cache_control" in node:
                return True
            # Message and schema values are mostly strings. Skip those
            # leaves here instead of pushing and popping each one.
            for child in node.values():
                if type(child) is not str:
                    stack.append(child)
        elif isinstance(node, list):
            stack.extend(node)
    return False


def prompt_bound(messages: list[dict[str, Any]], extra: Optional[dict[str, Any]] = None) -> PromptBound:
    return _prompt_bound(messages, extra, include_usage=False)[0]


_Size = TypeVar("_Size", int, tuple[int, int])


def _text_sizer(measure: Callable[..., _Size]) -> Callable[[str], _Size]:
    # Share the comparison logic, never results, between tolerant routing
    # estimates and strict reservation sizing. Each pass gets fresh state.
    # Equal-length ASCII headings contribute identical token and byte counts.
    previous = ""
    previous_size = None
    suffix = None
    compare_headers = True
    scripts = None

    def text_size(text: str) -> _Size:
        nonlocal previous, previous_size, compare_headers, scripts, suffix
        if type(text) is not str or text.isascii() or len(text) < 1024:
            return measure(text)
        if previous_size is not None and len(text) == len(previous):
            if text == previous:
                return previous_size
            if compare_headers:
                tail = suffix
                if tail is None:
                    end = text.find("\n", 0, 256) + 1
                    if end and previous[:end].isascii():
                        tail = previous[end:]
                if tail is not None:
                    if text[:len(text) - len(tail)].isascii() and text.endswith(tail):
                        # Reuse the slice for later files, bounding the retained copy.
                        if len(tail) <= 32768:
                            suffix = tail
                        return previous_size
                    compare_headers = False
        if scripts is None:
            scripts = NonAsciiCache()
        previous_size = measure(text, cache=scripts)
        previous = text
        suffix = None
        return previous_size

    return text_size


def claude_pdf_estimate(byte_estimate: int, pages: int | None) -> int:
    """Estimate inline usage from size, capped by the visible page count when available."""
    if pages:
        byte_estimate = min(byte_estimate, int(media_sizing.pdf_tokens_bound("claude", (pages,), None)))
    return max(_IMAGE_PART_TOKEN_ESTIMATE, byte_estimate)


def _prompt_bound(
    messages: list[dict[str, Any]], extra: Optional[dict[str, Any]], *, include_usage: bool,
    pdf_estimate: Callable[[int, int | None], int] | None = None,
) -> tuple[PromptBound, int]:
    text_size = _text_sizer(estimate_tokens_and_bytes)
    usage = 0
    # Charging the fixed tool overhead on plain text would exhaust small token limits.
    has_tools = bool(extra) and any(extra.get(k) is not None for k in ("tools", "tool_choice", "functions", "function_call"))
    total, low, unbounded = (_TOOLS_OVERHEAD_TOKENS if has_tools else 0), 0, False
    dims: list[Dims] = []
    pages: list[Optional[int]] = []
    audio: list[Optional[float]] = []
    audio_estimate = 0.0
    extra_text_tokens = 0
    # Only parts that can hold a cache_control key need a walk. Rendered JSON
    # never escapes its letters, so a text search rules out most of them.
    cacheable: list[Any] = []
    for m in messages:
        total += _PER_MESSAGE_OVERHEAD_TOKENS
        for key, value in m.items():
            if type(value) is str and value.isascii():  # one byte per character
                size = len(value)
                total += size
                if include_usage and key == "content":
                    usage += math.ceil(size / ASCII_CHARS_PER_TOKEN)
            elif key == "content" and isinstance(value, list):
                for part in value:
                    ptype = part.get("type") if isinstance(part, dict) else None
                    if ptype != "text" or len(part) != 2 or type(part.get("text")) is not str:
                        cacheable.append(part)
                    if ptype == "text":
                        text = part.get("text")
                        if include_usage and isinstance(text, str):
                            tokens, size = text_size(text)
                            usage += tokens
                            total += size
                        else:
                            total += len(str(text or "").encode("utf-8"))
                        continue
                    if isinstance(part, dict) and (history := _assistant_history(part)) is not None:
                        text, opaque = history
                        if include_usage:
                            tokens, size = text_size(text)
                            usage += tokens
                        else:
                            size = len(text.encode("utf-8"))
                        total += size + len(opaque.encode("utf-8"))
                        continue
                    estimate = _attachment_usage(ptype, part) if include_usage and isinstance(part, dict) else 0
                    if ptype == "image_url":
                        img = part.get("image_url")
                        low += isinstance(img, dict) and img.get("detail") == "low"
                        url = img.get("url") if isinstance(img, dict) else img
                        dims.append(media_sizing.inline_image_dims(url))
                    elif ptype == "file" and isinstance(file := part.get("file"), dict):
                        if (size := media_sizing.text_file_bytes(file)) is not None:
                            total += size
                        elif (pdf := media_sizing.pdf_part(file)) is not False:
                            pages.append(pdf)
                            if pdf_estimate is not None:
                                estimate = pdf_estimate(estimate, pdf)
                        else:
                            unbounded = True
                    elif ptype == "input_audio" and isinstance(part.get("input_audio"), dict):
                        seconds, estimated = media_sizing.audio_part(part["input_audio"])
                        audio.append(seconds)
                        audio_estimate += estimated
                    else:
                        unbounded = True
                    usage += estimate
            elif include_usage and key == "content" and isinstance(value, str):
                tokens, size = text_size(value)
                usage += tokens
                total += size
            elif isinstance(value, str):
                total += len(value.encode("utf-8"))
            elif value is not None:  # tool_calls, function_call, ...: counted as their JSON
                if key in ("tool_calls", "function_call"):
                    rendered = render_json(value)
                    if "cache_control" in rendered:
                        cacheable.append(value)
                    tokens, size = json_tokens_and_ascii_size(rendered)
                    extra_text_tokens += tokens
                    total += size
                else:
                    cacheable.append(value)
                    total += len(json.dumps(value, default=str))
        if "cache_control" in m:
            cacheable.append(m)
    sized = set()
    for key in ("tools", "tool_choice", "response_format", "functions", "function_call"):
        if extra and extra.get(key) is not None:
            value = extra[key]
            repeated = repeated_key(value) if key == "tools" else None
            if repeated is not None:
                tokens, size, cached = repeated_json_size(repeated)
            else:
                rendered = render_json(value)
                tokens, size = json_tokens_and_ascii_size(rendered)
                cached = "cache_control" in rendered
            if not cached:
                sized.add(key)
            total += size
            extra_text_tokens += tokens
    if extra:
        cacheable.append({key: value for key, value in extra.items() if key not in sized})
    return PromptBound(total, len(dims), low, unbounded, has_cache_control(cacheable),
                       tuple(dims), tuple(pages), tuple(audio),
                       audio_tokens=math.ceil(audio_estimate * media_sizing.AUDIO_TOKENS_PER_SECOND),
                       audio_out=bool(extra) and "audio" in (extra.get("modalities") or []),
                       extra_text_tokens=extra_text_tokens), usage


def choices(extra: Optional[dict[str, Any]]) -> int:
    n = (extra or {}).get("n")
    return n if type(n) is int and n > 1 else 1


def completion_size(prompt: int, extra: Optional[dict[str, Any]] = None) -> int:
    """Reserve half the estimated prompt as output, within any requested output limit."""
    completion_per_choice = max(16, prompt // 2)
    extra = extra or {}
    output_limits = [
        value
        for field in ("max_tokens", "max_completion_tokens", "max_output_tokens")
        if type(value := extra.get(field)) is int and value > 0
    ]
    if output_limits:
        # Allow for either precedence when both chat limit fields are set.
        completion_per_choice = min(completion_per_choice, max(output_limits))
    return completion_per_choice * choices(extra)


def token_sizes(
    messages: list[dict[str, Any]], extra: Optional[dict[str, Any]] = None, *,
    opaque: tuple[str, ...] = (),
    pdf_estimate: Callable[[int, int | None], int] | None = None,
) -> tuple[int, int, PromptBound]:
    """Size a prompt. ``opaque`` holds encrypted payloads whose text cannot be estimated.

    Those count one token per UTF-8 byte, in both the estimate and its ceiling.
    """
    bound, usage = _prompt_bound(messages, extra, include_usage=True, pdf_estimate=pdf_estimate)
    if opaque:
        size = sum(len(value.encode("utf-8")) for value in opaque)
        usage += size
        bound = replace(bound, text=bound.text + size)
    # Input audio is estimated from the clip (bound.audio_tokens); price_call prices it, and a
    # spoken reply, at the model's audio rates.
    prompt = usage + bound.audio_tokens + bound.extra_text_tokens
    return prompt, completion_size(prompt, extra), bound


def with_images(
    sizes: tuple[int, int, PromptBound], extra: dict[str, Any], images: list[dict[str, Any]],
) -> tuple[int, int, PromptBound]:
    """Add the images that a Responses text view leaves out. Each has a url and a detail."""
    prompt, _, bound = sizes
    prompt += len(images) * _IMAGE_PART_TOKEN_ESTIMATE
    return prompt, completion_size(prompt, extra), replace(
        bound, images=len(images), low_detail_images=sum(image["detail"] == "low" for image in images),
        image_dims=tuple(media_sizing.inline_image_dims(image["url"]) for image in images),
    )


_MEDIA_BLOCKS = ("image", "document", "search_result")


def _messages_media(messages: Any) -> tuple[int, list[str | None], list[str]]:
    """Find media omitted by the text view, including tool results but never tool arguments."""
    images = 0
    documents: list[str | None] = []
    text: list[str] = []
    stack = [(messages, False)]
    while stack:
        content, inline = stack.pop()
        for block in content if isinstance(content, list) else (content,):
            if not inline and isinstance(block, dict) and block.get("type") not in _MEDIA_BLOCKS:
                # Only nested media can matter here. Most turns and tool results hold none.
                nested = block.get("content")
                if isinstance(nested, list):
                    for part in nested:
                        if isinstance(part, dict) and ("content" in part or part.get("type") in _MEDIA_BLOCKS):
                            stack.append((nested, False))
                            break
                elif isinstance(nested, dict):
                    stack.append((nested, False))
                continue
            if not isinstance(block, dict):
                if inline and isinstance(block, str):
                    text.append(block)
                continue
            kind = block.get("type")
            if kind == "text" and inline and isinstance(block.get("text"), str):
                text.append(block["text"])
            elif kind == "image":
                images += 1
            elif kind == "document":
                text.extend(block[key] for key in ("title", "context") if isinstance(block.get(key), str))
                source = block.get("source")
                if isinstance(source, dict) and source.get("type") == "text" and isinstance(source.get("data"), str):
                    text.append(source["data"])
                elif isinstance(source, dict) and source.get("type") == "content":
                    stack.append((source.get("content"), True))
                else:
                    # The source may be a URL, a file ID or an inline PDF. Never fetch it.
                    data = source.get("data") if isinstance(source, dict) else None
                    documents.append(data if isinstance(data, str) else None)
            elif kind == "search_result":
                text.extend(block[key] for key in ("title", "source") if isinstance(block.get(key), str))
                stack.append((block.get("content"), True))
            elif isinstance(block.get("content"), (list, dict)):
                stack.append((block["content"], inline))
    return images, documents, text


def claude_media_sizes(
    sizes: tuple[int, int, PromptBound], extra: dict[str, Any], messages: Any,
) -> tuple[int, int, PromptBound]:
    """Include native attachments in admission without fetching provider resources."""
    prompt, completion, bound = sizes
    images, documents, text = _messages_media(messages) if messages else (0, [], [])
    if not (bound.images or images or documents or text):
        return sizes
    size = bound.text
    for part in text:
        tokens, length = estimate_tokens_and_bytes(part)
        prompt += tokens
        size += length
    pages = []
    for data in documents:
        count = media_sizing.claude_pdf_pages(data)
        pages.append(count)
        estimate = len(data) * 3 // 16 if data else 0  # four decoded bytes per token
        prompt += claude_pdf_estimate(estimate, count)
    prompt += images * _IMAGE_PART_TOKEN_ESTIMATE
    bound = replace(
        bound, text=size, images=bound.images + images, image_dims=bound.image_dims + (None,) * images,
        pdf_pages=bound.pdf_pages + tuple(pages),
    )
    completion = completion_size(prompt, extra)
    # The higher resolution affects input only. Keep the usual output estimate.
    prompt += bound.images * (media_sizing.CLAUDE_IMAGE_TOKENS - _IMAGE_PART_TOKEN_ESTIMATE)
    return prompt, completion, bound
