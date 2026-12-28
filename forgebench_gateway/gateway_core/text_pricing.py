"""Opt-in standalone token pricing for text inference.

Use the same integer monetary unit for every store and rate. TextRates
assumes flat input and output prices. MessagesRates distinguishes native
Anthropic cache reads and writes. OpenAIChatRates and
OpenAIResponsesRates price cached input on their respective endpoints.
Separate tool and media charges are excluded. Actual spend can exceed
reservations. Reconcile pending holds offline.
"""

from __future__ import annotations

from collections.abc import Awaitable, Callable, Mapping
from dataclasses import dataclass, field
from math import ceil, inf
from typing import TYPE_CHECKING

from . import media_sizing, strict_holds
from .budget import BudgetStore, Hold, _amount, budget_admit
from .errors import ConfigurationError, GatewayError, LimitExceeded
from .rate_limit import keep_estimate
from .results import PATH_COUNT_TOKENS, PATH_MESSAGES, PATH_RESPONSES, PATH_RESPONSES_COMPACT

if TYPE_CHECKING:
    from ..providers.execution import Call, Finish, Outcome

NOT_ONLY_TOKENS = (
    "A budget covers tokens at the model's normal price and web searches. Remove other tools that the provider "
    "runs, faster service tiers, audio and files from the request"
)
NO_SEARCH_PRICE = (
    "Web search has no price here, so it is unavailable with a budget. Turn it off in your client "
    '(Codex: web_search = "disabled"), or ask the operator to set web_search_per_call in this model\'s price'
)
NO_PRICE = "This model has no price for this operation, so it is unavailable with a budget"
NO_IMAGE_RULE = "No rule is known for how this model bills images, so they are unavailable with a budget"
NO_LIMIT = "Provide one positive output limit and a valid choice count"
NO_LONGEST = (
    "Set an output limit in the request, or ask the operator to set max_output_tokens in this model's price"
)


@dataclass(frozen=True, slots=True)
class TextRates:
    input_per_token: int
    output_per_token: int
    reserve_max_output: bool = field(default=False, kw_only=True, compare=False)
    # The longest reply the model can give. Responses clients like Codex send no limit of their own.
    max_output_tokens: int | None = field(default=None, kw_only=True, compare=False)

    # Searches that the provider runs. The limit goes into requests that set none.
    web_search_per_call: int | None = field(default=None, kw_only=True, compare=False)
    max_web_searches: int = field(default=10, kw_only=True, compare=False)

    def __post_init__(self) -> None:
        _amount(self.input_per_token)
        _amount(self.output_per_token)
        if self.web_search_per_call is not None:
            _amount(self.web_search_per_call)
        if type(self.max_web_searches) is not int or not 0 < self.max_web_searches <= 1000:
            raise ConfigurationError("Expected 1 to 1000 for max_web_searches")
        if type(self.reserve_max_output) is not bool:
            raise ConfigurationError("Expected a boolean for reserve_max_output")
        if self.max_output_tokens is not None and (
            type(self.max_output_tokens) is not int or not 0 < self.max_output_tokens < 2**53
        ):
            raise ConfigurationError("Expected a positive integer for max_output_tokens")

    def cost(self, prompt: int, completion: int) -> int:
        _amount(prompt)
        _amount(completion)
        return prompt * self.input_per_token + completion * self.output_per_token


@dataclass(frozen=True, slots=True)
class MessagesRates:
    """Per-token Anthropic Messages prices. Short writes last 5m, long writes 1h."""

    normal: int
    read: int
    short: int
    long: int
    output: int

    def __post_init__(self) -> None:
        for n in (self.normal, self.read, self.short, self.long, self.output):
            _amount(n)

    def cost(self, prompt: int, completion: int) -> int:
        """Reserve at the most expensive input rate until cache usage is known."""
        _amount(prompt)
        _amount(completion)
        return (
            prompt * max(self.normal, self.read, self.short, self.long)
            + completion * self.output
        )

    def settle(
        self, usage: dict, prompt: int, completion: int, evidence: dict | None
    ) -> int | None:
        read = usage.get("cache_read_input_tokens", 0)
        writes = usage.get("cache_creation_input_tokens", 0)
        if any(type(n) is not int or n < 0 for n in (read, writes)):
            return None
        normal = prompt - read - writes
        if normal < 0 or not isinstance(evidence, dict):
            return None
        five, hour = "ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"
        if "cache_creation" in evidence:
            mix = evidence["cache_creation"]
            if not isinstance(mix, dict) or mix.keys() - {five, hour}:
                return None
            short, long = mix.get(five, 0), mix.get(hour, 0)
            if any(type(n) is not int or n < 0 for n in (short, long)):
                return None
            if short + long != writes:
                return None
        elif writes and self.short != self.long:
            return None
        else:
            short, long = writes, 0
        return (
            normal * self.normal
            + read * self.read
            + short * self.short
            + long * self.long
            + completion * self.output
        )


@dataclass(frozen=True, slots=True)
class _OpenAITextRates:
    normal: int
    read: int
    output: int

    def __post_init__(self) -> None:
        for n in (self.normal, self.read, self.output):
            _amount(n)

    def cost(self, prompt: int, completion: int) -> int:
        _amount(prompt)
        _amount(completion)
        return prompt * max(self.normal, self.read) + completion * self.output

    def _charge(self, prompt: int, completion: int, read: object, reasoning: object) -> int | None:
        if type(read) is not int or not 0 <= read <= prompt:
            return None
        # Reasoning is already included in the output count.
        if type(reasoning) is not int or not 0 <= reasoning <= completion:
            return None
        return (prompt - read) * self.normal + read * self.read + completion * self.output


@dataclass(frozen=True, slots=True)
class OpenAIChatRates(_OpenAITextRates):
    """Native OpenAI Chat text only. Missing cache counts leave the hold pending."""

    def settle(self, usage: dict, prompt: int, completion: int) -> int | None:
        inputs = usage.get("prompt_tokens_details")
        outputs = usage.get("completion_tokens_details", {})
        if not isinstance(inputs, dict) or not isinstance(outputs, dict):
            return None
        for details in (inputs, outputs):
            audio = details.get("audio_tokens", 0)
            if type(audio) is not int or audio != 0:
                return None
        return self._charge(
            prompt, completion, inputs.get("cached_tokens"), outputs.get("reasoning_tokens", 0)
        )


@dataclass(frozen=True, slots=True)
class OpenAIResponsesRates(_OpenAITextRates):
    """Native OpenAI Responses and compaction text only. Require a witnessed cache count."""

    def settle(self, evidence: dict | None, prompt: int, completion: int) -> int | None:
        if not isinstance(evidence, dict):
            return None
        return self._charge(
            prompt, completion, evidence.get("cached_tokens"), evidence.get("reasoning_tokens", 0)
        )


_Rate = TextRates | MessagesRates | OpenAIChatRates | OpenAIResponsesRates


@dataclass(frozen=True, slots=True)
class PricedTextFinish:
    """Settlement for a reservation made against an exact text catalog price."""

    finish: Finish

    async def __call__(self, outcome: Outcome) -> None:
        await self.finish(outcome)


def scoped_text_budget_admit(
    stores: Mapping[str, BudgetStore],
    rates: Mapping[tuple[str, str], _Rate],
    attempt_id: Callable[[Call], str],
) -> Callable[[str, Call], Awaitable[Finish]]:
    """Pass to create_app(client_admit=...). Supply a stable opaque ID per send.

    Keys are exact (provider, upstream_model) pairs. Build a new hook to
    change rates so outstanding attempts settle at their original prices.
    """
    prices = dict(rates)
    if any(not isinstance(rate, _Rate) for rate in prices.values()):
        raise ValueError("Expected explicit text rates")

    def lookup(client_id: str, call: Call) -> _Rate | None:
        return prices.get((call.provider, call.upstream_model))

    return _text_admit(stores, lookup, attempt_id)


def client_text_budget_admit(
    stores: Mapping[str, BudgetStore],
    rates: Mapping[tuple[str, str, str], _Rate],
    attempt_id: Callable[[Call], str],
) -> Callable[[str, Call], Awaitable[Finish]]:
    """Pass as client_admit with a distinct store per client and period.

    Supply exact (client_id, provider, upstream_model) triples only. Missing
    prices deny admission. Rebuild the hook to change the catalog.
    """
    prices = dict(rates)
    for key, rate in prices.items():
        if (
            not isinstance(key, tuple)
            or len(key) != 3
            or any(type(part) is not str or not part.strip() for part in key)
        ):
            raise ValueError("Expected client, provider and upstream model")
        if not isinstance(rate, _Rate):
            raise ValueError("Expected explicit text rates")  # noqa: TRY004 - catalog validation API

    def lookup(client_id: str, call: Call) -> _Rate | None:
        return prices.get((client_id, call.provider, call.upstream_model))

    return _text_admit(stores, lookup, attempt_id)


def client_endpoint_text_budget_admit(
    stores: Mapping[str, BudgetStore],
    rates: Mapping[tuple[str, str, str, str], _Rate],
    attempt_id: Callable[[Call], str],
) -> Callable[[str, Call], Awaitable[Finish]]:
    """Pass as client_admit with a distinct store per client and period.

    Supply exact (client_id, path, provider, upstream_model) keys only. Missing
    prices deny admission. Rebuild the hook to change the catalog.
    """
    prices = dict(rates)
    for key, rate in prices.items():
        if (
            not isinstance(key, tuple)
            or len(key) != 4
            or any(type(part) is not str or not part.strip() for part in key)
        ):
            raise ValueError("Expected client, path, provider and upstream model")
        if not isinstance(rate, _Rate):
            raise ValueError("Expected explicit text rates")  # noqa: TRY004 - catalog validation API

    def lookup(client_id: str, call: Call) -> _Rate | None:
        return prices.get((client_id, call.path, call.provider, call.upstream_model))

    return _text_admit(stores, lookup, attempt_id)


def _text_admit(
    stores: Mapping[str, BudgetStore],
    lookup: Callable[[str, Call], _Rate | None],
    attempt_id: Callable[[Call], str],
) -> Callable[[str, Call], Awaitable[Finish]]:
    # Its package imports this module.
    from ..providers import web_search

    async def admit(client_id: str, call: Call) -> Finish:
        if call.path == PATH_COUNT_TOKENS:
            # Anthropic's token counting guide: "Token counting is free to use".
            return keep_estimate
        store = stores.get(client_id)
        if store is None:
            raise GatewayError(403, "Gateway budget unavailable")
        rate = lookup(client_id, call)
        if rate is None:
            raise GatewayError(400, NO_PRICE)

        def quote(call: Call) -> Hold:
            if isinstance(rate, MessagesRates) and (
                call.path != PATH_MESSAGES or call.provider != "anthropic"
            ):
                raise GatewayError(400, NO_PRICE)
            if isinstance(rate, OpenAIChatRates) and (
                call.path != "/v1/chat/completions" or call.provider != "openai"
            ):
                raise GatewayError(400, NO_PRICE)
            if isinstance(rate, OpenAIResponsesRates) and (
                call.path not in (PATH_RESPONSES, PATH_RESPONSES_COMPACT) or call.provider != "openai"
            ):
                raise GatewayError(400, NO_PRICE)
            if call.path not in ("/v1/chat/completions", PATH_MESSAGES, PATH_RESPONSES, PATH_RESPONSES_COMPACT):
                raise GatewayError(400, NO_PRICE)
            bound = call.prompt_bound
            if (
                bound.unbounded
                or bound.pdf_pages
                or bound.audio_seconds
                or bound.audio_tokens
                or bound.audio_out
            ):
                # Clients retry a 503, and this request will never fit.
                raise GatewayError(400, NOT_ONLY_TOKENS)
            pictures = 0
            if bound.images:
                pictures = media_sizing.billed_image_tokens(
                    call.provider, call.upstream_model, bound.images, bound.low_detail_images, bound.image_dims,
                )
                if pictures == inf:
                    raise GatewayError(400, NO_IMAGE_RULE)
            reserve_max = isinstance(rate, TextRates) and rate.reserve_max_output
            completion = call.requested_output_tokens if reserve_max else call.estimated_completion_tokens
            # The estimate has a typical size for each image. Hold the largest one instead.
            prompt = call.estimated_prompt_tokens + max(0, pictures - bound.images * (
                media_sizing.CLAUDE_IMAGE_TOKENS if call.provider == "anthropic" else 1500
            ))
            if reserve_max:
                if completion is None and call.choices is not None and rate.max_output_tokens is not None:
                    completion = rate.max_output_tokens * call.choices
                if completion is None:
                    raise GatewayError(400, NO_LIMIT if call.choices is None else NO_LONGEST)
                ceiling = bound.text if call.input_ceiling is None else call.input_ceiling
                prompt = max(prompt, ceil(ceiling) + pictures)
            if completion is None:
                raise GatewayError(400, NO_LIMIT)
            searched = 0
            if call.searches != 0:
                if not isinstance(rate, TextRates) or rate.web_search_per_call is None or call.searches is None:
                    raise GatewayError(400, NO_SEARCH_PRICE)
                block = web_search.block_tokens(call.upstream_model)
                searched = call.searches * (rate.web_search_per_call + block * rate.input_per_token)
                prompt += web_search.FOUND_TOKENS
            estimate = rate.cost(prompt, completion) + searched
            # Keep maximum-output holds representable across both policy stores.
            if reserve_max and estimate > 2**53 - 1:
                raise LimitExceeded("Gateway budget exceeded", code="insufficient_quota")
            return Hold(attempt_id(call), estimate, strict=reserve_max and call.searches == 0)

        def measure(call: Call, outcome: Outcome) -> int | None:
            if outcome.unsent or outcome.turned_away:
                return 0
            strict = isinstance(rate, TextRates) and rate.reserve_max_output
            if strict and outcome.implausible and outcome.claimed is not None:
                outcome = outcome.claimed  # Checked below against what the model can do.
            if outcome.usage_unverified or (call.stream and not outcome.usage_final):
                return None
            usage = outcome.usage
            if not isinstance(usage, dict):
                return None
            prompt = usage.get("prompt_tokens")
            completion = usage.get("completion_tokens")
            if any(type(n) is not int or n < 0 for n in (prompt, completion)):
                return None
            total = usage.get("total_tokens", prompt + completion)
            if type(total) is not int or total != prompt + completion:
                return None
            if strict and not strict_holds.possible(
                call.provider, call.upstream_model, prompt, completion,
                (rate.max_output_tokens or call.requested_output_tokens or 0) * (call.choices or 1), call.searches or 0,
            ):
                return None
            if isinstance(rate, MessagesRates):
                return rate.settle(
                    usage,
                    prompt,
                    completion,
                    getattr(outcome, "messages_evidence", None),
                )
            if isinstance(rate, OpenAIChatRates):
                return rate.settle(usage, prompt, completion)
            if isinstance(rate, OpenAIResponsesRates):
                return rate.settle(getattr(outcome, "responses_evidence", None), prompt, completion)
            total = rate.cost(prompt, completion)
            if call.searches != 0:
                if outcome.searches is None:
                    return None
                total += outcome.searches * rate.web_search_per_call
                block = outcome.searches * web_search.block_tokens(call.upstream_model)
                if prompt < block:  # So the reported input cannot contain it.
                    total += block * rate.input_per_token
            return total

        finish = await budget_admit(store, quote, measure)(call)
        if call.path == PATH_RESPONSES_COMPACT or (
            call.path == PATH_RESPONSES and call.provider == "azure"
        ):
            return PricedTextFinish(finish)
        return finish

    return admit
