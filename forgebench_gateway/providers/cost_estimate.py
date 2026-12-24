"""HTTP boundary for local quotes. Only the operator supplies rates."""

from fastapi import HTTPException, Request
from fastapi.responses import JSONResponse

from ..gateway_core.cost_estimate import (
    EstimateRequest, InvalidEstimate, QuoteRates, UnpricedEstimate, estimate, parse_estimate,
    token_rates,
)
from .request_json import strict_json

PATH = "/v1/cost/estimate"
_MAX_BYTES = 16 * 1024


async def read(request: Request) -> EstimateRequest:
    if request.scope.get("query_string"):
        raise HTTPException(400, "Cost estimates do not accept query parameters")
    raw = bytearray()
    async for chunk in request.stream():
        if len(chunk) > _MAX_BYTES - len(raw):
            raise HTTPException(413, "Cost estimate exceeds 16 KiB")
        raw.extend(chunk)
    try:
        return parse_estimate(strict_json(bytes(raw)))
    except InvalidEstimate as exc:
        raise HTTPException(400, str(exc)) from None
    except (ValueError, RecursionError, OverflowError):
        raise HTTPException(400, "Invalid cost estimate JSON") from None


def advertised_rates(rates: QuoteRates | None) -> dict[str, float]:
    if rates is None:
        return {}
    try:
        return {name: rate for name, rate in token_rates(rates).items() if rate is not None}
    except UnpricedEstimate:
        return {}


def response(request: EstimateRequest, rates: QuoteRates | None) -> JSONResponse:
    if rates is not None:
        try:
            return JSONResponse(estimate(request, rates), headers={"Cache-Control": "no-store"})
        except UnpricedEstimate:
            pass
    raise HTTPException(400, "A USD quote is unavailable for this request")
