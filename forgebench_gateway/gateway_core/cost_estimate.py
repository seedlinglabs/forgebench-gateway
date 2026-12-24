"""Calculate per-request USD quotes for text token counts at resolved rates."""

from dataclasses import dataclass
from decimal import MAX_EMAX, MIN_EMIN, Context, Decimal, localcontext
from math import isfinite

# Keep every count exact for clients that decode JSON numbers as binary64.
MAX_COUNT = (1 << 53) - 1
_COUNT_DIGITS = len(str(MAX_COUNT))
_COUNT_FIELDS = (
    "input_tokens",
    "output_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
)
_REQUIRED_FIELDS = ("model", "input_tokens", "output_tokens")
_ALLOWED_FIELDS = frozenset(("model", *_COUNT_FIELDS))
_ZERO = Decimal(0)


class InvalidEstimate(ValueError):
    """The request is outside the supported text token-count schema."""


class UnpricedEstimate(ValueError):
    """The supplied rates cannot produce a usable quote."""


@dataclass(frozen=True, slots=True)
class EstimateRequest:
    model: str
    input_tokens: int
    output_tokens: int
    cache_read_input_tokens: int = 0
    cache_creation_input_tokens: int = 0

    def __post_init__(self) -> None:
        if (not isinstance(self.model, str) or not self.model.strip()
                or len(self.model) > 512 or not self.model.isprintable()):
            raise InvalidEstimate("model must be a nonempty alias")
        for field in _COUNT_FIELDS:
            count = getattr(self, field)
            if type(count) is not int or not 0 <= count <= MAX_COUNT:
                raise InvalidEstimate(
                    f"{field} must be an integer from 0 to {MAX_COUNT}"
                )
        if (
            self.cache_read_input_tokens + self.cache_creation_input_tokens
            > self.input_tokens
        ):
            raise InvalidEstimate(
                "cache token counts together cannot exceed input_tokens"
            )


@dataclass(frozen=True, slots=True)
class QuoteRates:
    """Resolved per-token USD rates. None means the cache rate is unknown."""

    input: Decimal
    output: Decimal
    read: Decimal | None = None
    write: Decimal | None = None


def parse_estimate(body: dict) -> EstimateRequest:
    """Validate a decoded request body and preserve the exact requested alias."""
    if not isinstance(body, dict):
        raise InvalidEstimate("request body must be an object")
    for field in _REQUIRED_FIELDS:
        if field not in body:
            raise InvalidEstimate(f"{field} is required")
    if body.keys() - _ALLOWED_FIELDS:
        raise InvalidEstimate("request contains unsupported fields")
    return EstimateRequest(**body)


def _json_number(amount: Decimal) -> float:
    number = float(amount)
    if not isfinite(number) or (number == 0 and not amount.is_zero()):
        raise UnpricedEstimate("token rates and costs must fit finite JSON numbers")
    return number if number else 0.0


def _json_rate(rate: Decimal | None, *, required: bool) -> float | None:
    if rate is None and not required:
        return None
    if not isinstance(rate, Decimal) or not rate.is_finite() or rate < 0:
        raise UnpricedEstimate(
            "a required or supplied token rate is unavailable or invalid"
        )
    return _json_number(rate)


def token_rates(rates: QuoteRates, request: EstimateRequest | None = None) -> dict[str, float | None]:
    """Validate rates for discovery or a quote. Cache rates are required only for billed cache tokens."""
    return {
        "input_cost_per_token": _json_rate(rates.input, required=True),
        "output_cost_per_token": _json_rate(rates.output, required=True),
        "cache_read_input_token_cost": _json_rate(
            rates.read, required=request is not None and request.cache_read_input_tokens > 0
        ),
        "cache_creation_input_token_cost": _json_rate(
            rates.write, required=request is not None and request.cache_creation_input_tokens > 0
        ),
    }


def estimate(request: EstimateRequest, rates: QuoteRates) -> dict:
    """Return a JSON-ready quote using cache costs as shares of the input cost."""
    prices = token_rates(rates, request)

    read_tokens = request.cache_read_input_tokens
    write_tokens = request.cache_creation_input_tokens
    plain_tokens = request.input_tokens - read_tokens - write_tokens

    # Allow for the full span of rate digits, the token multiplier and a sum carry.
    calculation_rates = tuple(
        rate or _ZERO for rate in (rates.input, rates.output, rates.read, rates.write)
    )
    highest_place = max(rate.adjusted() for rate in calculation_rates)
    lowest_place = min(int(rate.as_tuple().exponent) for rate in calculation_rates)
    precision = highest_place - lowest_place + _COUNT_DIGITS + 2
    with localcontext(Context(prec=precision, Emin=MIN_EMIN, Emax=MAX_EMAX)):
        plain_unit, output_unit, read_unit, write_unit = calculation_rates
        read_cost = read_tokens * read_unit
        write_cost = write_tokens * write_unit
        input_cost = plain_tokens * plain_unit + read_cost + write_cost
        output_cost = request.output_tokens * output_unit
        total_cost = input_cost + output_cost

    return {
        "model": request.model,
        "input_tokens": request.input_tokens,
        "output_tokens": request.output_tokens,
        "cache_read_input_tokens": read_tokens,
        "cache_creation_input_tokens": write_tokens,
        "cost_per_request": _json_number(total_cost),
        "input_cost_per_request": _json_number(input_cost),
        "output_cost_per_request": _json_number(output_cost),
        "cache_read_cost_per_request": _json_number(read_cost),
        "cache_creation_cost_per_request": _json_number(write_cost),
        **prices,
    }
