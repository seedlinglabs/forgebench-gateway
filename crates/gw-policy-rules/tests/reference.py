"""Random cases answered by the Python gateway, one JSON object per line.

Usage: reference.py MODE SEED COUNT. The Rust tests start this file, replay each
case and compare. Large integers and floats travel as text.
"""

import asyncio
import contextlib
import dataclasses
import json
import random
import sys
from decimal import Decimal
from math import inf, nan

from forgebench_gateway.gateway_core import (
    budget_evidence, budget_policy, cost_estimate, deployment_pool, deployment_state, error_context,
    errors, media_sizing, rate_limit, text_pricing, tool_permissions,
)
from forgebench_gateway.prompt_sizing import PromptBound
from forgebench_gateway.providers import deployment_config, execution, plausible, unit_execution
from forgebench_gateway.standalone_deployments import DeploymentGroups

import httpx

MASK = (1 << 64) - 1
TEXT_PATHS = [
    "/v1/chat/completions", "/v1/messages", "/v1/responses", "/v1/responses/compact",
    "/v1/messages/count_tokens", "/v1/responses/input_tokens",
]
UNIT_PATHS = ["/v1/embeddings", "/v1/audio/speech", "/v1/rerank", "/v1/ocr"]


def emit(value):
    sys.stdout.write(json.dumps(value) + "\n")


class SplitMix(random.Random):
    """Python's own randrange over the 64-bit source that the Rust test also uses."""

    def __init__(self, state):
        super().__init__(0)
        self.state = state

    def word(self):
        self.state = (self.state + 0x9E3779B97F4A7C15) & MASK
        z = self.state
        z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & MASK
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & MASK
        return z ^ (z >> 31)

    def getrandbits(self, k):
        if k <= 64:
            return self.word() >> (64 - k)
        low = self.word()
        return low | self.word() >> (128 - k) << 64


# Pools


def replicas(r, n, strategy, *, wild=False):
    big = r.random() < 0.1

    def column(chance, low, high, *, every=False):
        if r.random() > chance:
            return None
        values = [
            None if not every and r.random() < 0.3 else
            r.randint(1 << 60, MASK) if big and r.random() < 0.5 else r.randint(low, high)
            for _ in range(n)
        ]
        return tuple(values)

    usage = strategy == "usage_based"
    if usage:
        weights = (1,) * n
    elif strategy == "simple_shuffle" and r.random() < 0.6:
        weights = tuple(r.choice([None, None, r.randint(1, 9)]) for _ in range(n)) if r.random() < 0.5 else (None,) * n
    else:
        weights = tuple(r.choice([1, 1, 2, 3, 7, r.randint(1, 1000)]) for _ in range(n))
    cooldown = r.choice([0, 1, 5, 30, 60, r.randint(1, 3600)])
    options = {
        "cooldown_seconds": cooldown,
        "allowed_fails": r.choice([None, 0, 1, 3, 100]) if cooldown else None,
        "max_parallel_requests": column(0.5, 1, 4),
        "rpm": column(1 if usage else 0.4, 1, 12, every=usage),
        "tpm": column(0.4, 20, 400),
        "order": tuple(r.choice([None, -1, 0, 1, 2]) for _ in range(n)) if r.random() < 0.3 else None,
        "max_input_tokens": column(0.3, 10, 300),
    }
    if wild:
        field = r.choice([*options, "weights", "none", "none"])
        if field == "weights":
            weights = tuple(r.choice([0, 1, 1000, 1001, None]) for _ in range(n))
        elif field == "cooldown_seconds":
            options[field] = r.choice([0, 3600, 3601])
        elif field == "allowed_fails":
            options[field] = r.choice([0, 100, 101])
        elif field in ("max_parallel_requests", "rpm", "tpm", "max_input_tokens"):
            options[field] = tuple(r.choice([0, 1, None]) for _ in range(n)) if r.random() < 0.7 else None
    return weights, options


def pool_json(strategy, weights, options):
    return {"strategy": strategy, "weights": weights, **options}


def configs(r, count):
    for _ in range(count):
        n = r.choice([0, 1, 2, 3, 32, 33])
        strategy = r.choice(deployment_pool.DEPLOYMENT_STRATEGIES)
        weights, options = replicas(r, n, strategy, wild=True)
        single = r.random() < 0.3
        try:
            pool = deployment_pool.DeploymentPool(weights, strategy=strategy, allow_singleton=single, **options)
            result = [pool.single_attempt, pool.rpm_limited, pool.tpm_limited, pool.input_limited, pool.has_order]
        except ValueError as exc:
            result = str(exc)
        emit({"config": pool_json(strategy, weights, options), "single": single, "result": result})


def pools(r, count):
    """COUNT schedules, spread over the five strategies. One in fifty is long."""
    for number in range(count):
        strategy = deployment_pool.DEPLOYMENT_STRATEGIES[number % 5]
        n = r.choice([2, 2, 3, 4, 5, 8, 32])
        weights, options = replicas(r, n, strategy)
        source = SplitMix(r.getrandbits(64))
        seed = source.state
        deployment_pool.randrange = source.randrange
        now = [r.randrange(10**15)]

        def clock():
            seconds, rest = divmod(now[0], 10**9)
            return float(seconds) if rest == 0 else now[0] / 1e9

        pool = deployment_pool.DeploymentPool(weights, strategy=strategy, clock=clock, **options)
        live, ops = [], []
        pace = r.choice([10**7, 10**8, 10**9, 5 * 10**9])
        bias = r.uniform(0.35, 0.65)
        failing = r.choice([0.02, 0.2, 0.6])
        for _ in range(20_000 if number % 50 < 5 else 600):
            roll = r.random()
            if roll < 0.5:
                now[0] += r.randrange(pace)
            elif roll < 0.6:  # Exact boundaries.
                now[0] += r.choice([60, 30, 1, options["cooldown_seconds"]]) * 10**9
            elif roll < 0.605:
                now[0] = (now[0] // 10**9 + 1) * 10**9
            op = {"at": now[0]}
            roll = r.random()
            if roll < bias or not live:
                small = min((v for v in options["tpm"] or () if v), default=50)
                tokens = r.choice([None, r.randint(1, 20), r.randint(1, small), r.randint(1, 500)])
                if pool.tpm_limited and tokens is None and r.random() < 0.95:
                    tokens = 1
                if r.random() < 0.002:
                    tokens = 0
                size = r.choice([0, r.randint(0, 60), r.randint(0, 350)])
                if r.random() < (0.002 if pool.input_limited else 0.5):
                    size = None
                exclude = r.randrange(n + 1) if r.random() < 0.1 else None
                op |= {"op": "acquire", "tokens": tokens, "input": size, "exclude": exclude}
                try:
                    lease = pool.acquire(tokens, input_tokens=size, exclude=exclude)
                    live.append(lease)
                    op["result"] = lease.index
                except deployment_pool.DeploymentRefusal as exc:
                    retry = exc.retry_after
                    # An expired window of the excluded replica can give a negative delay here.
                    # Python never shows it. The port says zero.
                    op["result"] = [exc.code, exc.status_code, str(exc), None if retry is None else max(0, retry)]
                    op["negative"] = retry is not None and retry < 0
                except ValueError:
                    op["result"] = "missing"
            elif roll < 0.97:
                which = r.randrange(len(live))
                lease = live[which]
                if strategy == "latency_based" and r.random() < 0.7:
                    seconds = r.choice([
                        r.expovariate(1), r.expovariate(100), 0.0, 1e-7, r.uniform(0, 1e300), inf, nan, -1.0,
                    ])
                    lease.observe(seconds)
                    op |= {"op": "observe", "lease": which, "seconds": repr(seconds)}
                else:
                    live.pop(which)
                    failed = r.random() < failing
                    after = r.choice([None, None, 0, 1, 20, 5000, 1 << 63]) if failed else None
                    lease.release(failed=failed, retry_after=after)
                    op |= {"op": "release", "lease": which, "failed": failed, "after": after}
            else:
                op |= {"op": "cooling", "result": pool.all_cooling()}
            ops.append(op)
        emit({"config": pool_json(strategy, weights, options), "seed": str(seed), "ops": ops})


def groups(r, count):
    tags = ["a", "b", "x" * 64]
    for _ in range(count):
        aliases, pools_ = {}, {}
        for alias in r.sample(["m1", "m2", "m3"], r.randint(1, 3)):
            n = r.randint(2, 5)
            tagged = tuple(r.choice(tags) for _ in range(n)) if r.random() < 0.6 else None
            strategy = r.choice(deployment_pool.DEPLOYMENT_STRATEGIES)
            weights, options = replicas(r, n, strategy)
            config = deployment_config.DeploymentConfig(
                tuple(range(n)), strategy, weights, routing_tags=tagged, **options)
            pools_[alias] = config.bind_pools(deployment_pool.DeploymentPool)
            aliases[alias] = pool_json(strategy, weights, options) | {"tags": tagged}
        teams = r.sample(["t1", "t2", "t*", " "], r.randint(0, 3))
        teams = [t for t in teams if t in ("t1", "t2") or r.random() < 0.1]
        members = {f"c{i}": r.choice(teams) for i in range(3)} if teams else {}
        granted = set(members.values()) if r.random() < 0.9 else set(teams)
        grants = {
            team: {
                alias: r.choice([*tags[:2], "a", "b", "-", "é", ""] if r.random() < 0.1 else tags)
                for alias in ("m1", "m2", "m3") if r.random() < (0.8 if (aliases.get(alias) or {}).get("tags") else 0.05)
            } for team in granted
        } if r.random() < 0.8 else None
        case = {"aliases": aliases, "members": members, "grants": grants}
        try:
            bound = DeploymentGroups(pools_, grants, members)
        except ValueError:
            emit(case | {"result": None})
            continue
        answers = []
        for client in [None, *members]:
            access = None if client is None else type("Access", (), {"client_id": client})
            for alias in ("m1", "m2", "m3"):
                try:
                    group = bound.select(access, alias)
                    answer = None if group is None else [group.tag, group.targets, group.selector.single_attempt]
                except (PermissionError, KeyError) as exc:
                    answer = type(exc).__name__
                answers.append([client, alias, answer])
        emit(case | {"result": answers})


# Prices


class Store:
    async def reserve(self, hold):
        self.hold, self.actual = hold, "unset"
        return True

    async def settle(self, hold, actual):
        assert hold is self.hold
        self.actual = actual


LOOP = asyncio.new_event_loop()  # Settlement asks for a running loop.


def run(coroutine):
    return LOOP.run_until_complete(coroutine)


def admission(admit, store, call, outcome):
    try:
        finish = run(admit("client", call))
    except errors.GatewayError as exc:
        return {"refused": [exc.status_code, exc.detail, exc.code]}
    if finish is rate_limit.keep_estimate:
        return {"free": True}
    run(finish(outcome))
    actual = store.actual
    return {"estimate": str(store.hold.estimate), "charge": None if actual is None else str(actual)}


def rate(r):
    return r.choice([0, 1, 7, 300, 1500, r.randrange(10**6), r.randrange(1 << 64), r.randrange(1 << 127)])


def make_rates(kind, values):
    a, b, c, d, e = values
    return {
        "flat": lambda: text_pricing.TextRates(a, e),
        "reserve": lambda: text_pricing.TextRates(a, e, reserve_max_output=True),
        "capped": lambda: text_pricing.TextRates(a, e, reserve_max_output=True, max_output_tokens=1000),
        "messages": lambda: text_pricing.MessagesRates(a, b, c, d, e),
        "chat": lambda: text_pricing.OpenAIChatRates(a, b, e),
        "responses": lambda: text_pricing.OpenAIResponsesRates(a, b, e),
    }[kind]()


def wide(value):
    if isinstance(value, dict):
        return any(map(wide, value.values()))
    return type(value) is int and value > MASK


PLAIN = {"input": 1300, "choices": 1, "most": [1 << 24, 1 << 24]}


def text_case(kind, values, call, bound, outcome, *, priced=True, extent=PLAIN):
    rates = make_rates(kind, values)
    provider, model = call["provider"], "model"
    prices = {(provider, model): rates} if priced else {}
    store = Store()
    if kind in ("flat", "reserve", "capped"):
        admit = budget_policy.priced_hooks({"client": store}, prices, {}, lambda _: "id")[0]
    else:
        admit = text_pricing.scoped_text_budget_admit({"client": store}, prices, lambda _: "id")
    python_call = execution.Call(
        call["path"], "alias", provider, model, call["stream"], call["prompt"], call["completion"],
        PromptBound(1.0, **bound), None, call["requested"], *extent["most"],
        input_ceiling=extent["input"], choices=extent["choices"],
    )
    images = bound.get("images", 0)
    billed = media_sizing.billed_image_tokens(
        provider, model, images, bound.get("low_detail_images", 0), bound.get("image_dims", ())) if images else 0
    # Python counts every image once more in the estimate.
    extent = extent | {
        "images": None if billed == float("inf") else billed,
        "images_estimated": images * (media_sizing.CLAUDE_IMAGE_TOKENS if provider == "anthropic" else 1500),
    }
    fields = dict(outcome)
    delivered = fields.pop("delivered", None)
    if delivered is None:
        python_outcome = execution.Outcome("complete", status=200, **fields)
    else:
        python_outcome = execution.ChatReplayOutcome("complete", status=200, delivered_tokens=delivered, **fields)
    if not outcome["unsent"]:  # Nothing that was never sent reports usage.
        python_outcome = plausible.checked(python_call, python_outcome)
    media = any(value for name, value in bound.items()
                if name not in ("unbounded", "cache_writes", "images", "low_detail_images", "image_dims"))
    emit({
        "kind": kind, "extent": extent, "rates": [str(v) for v in values], "priced": priced, "call": call, "outcome": outcome,
        "bound": {"unbounded": bound.get("unbounded", False), "media": media,
                  "cache_writes": bound.get("cache_writes", False)},
        "wide": any(map(wide, outcome.values())),
        **admission(admit, store, python_call, python_outcome),
    })


JUNK = [None, True, False, -1, 1.0, 0.5, "3", [], {}, 1 << 64, 1 << 70]
FIVE, HOUR = "ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"


def junk(r, value, chance=0.05):
    return r.choice(JUNK) if r.random() < chance else value


def usage_of(r):
    top = r.choice([3, 1000, 10**6, MASK])
    prompt, completion = r.randint(0, top), r.randint(0, top)
    usage = {"prompt_tokens": junk(r, prompt), "completion_tokens": junk(r, completion)}
    if r.random() < 0.8:
        usage["total_tokens"] = junk(r, prompt + completion + (r.random() < 0.05))
    read = r.randint(0, prompt)
    writes = r.randint(0, prompt - read) + (r.random() < 0.05)
    if r.random() < 0.8:
        usage["cache_read_input_tokens"] = junk(r, read)
    if r.random() < 0.8:
        usage["cache_creation_input_tokens"] = junk(r, writes)
    if r.random() < 0.85:
        usage["prompt_tokens_details"] = junk(r, {
            key: junk(r, value) for key, value in
            (("cached_tokens", read + (r.random() < 0.05)), ("audio_tokens", int(r.random() < 0.05)))
            if r.random() < 0.8
        })
    if r.random() < 0.7:
        usage["completion_tokens_details"] = junk(r, {
            key: junk(r, value) for key, value in
            (("reasoning_tokens", r.randint(0, completion) + (r.random() < 0.05)),
             ("audio_tokens", int(r.random() < 0.05))) if r.random() < 0.7
        })
    for key in list(usage):
        if r.random() < 0.02:
            del usage[key]
    short = r.randint(0, max(0, writes))
    mix = {FIVE: junk(r, short), HOUR: junk(r, writes - short)}
    for key in list(mix):
        if r.random() < 0.1:
            del mix[key]
    if r.random() < 0.05:
        mix["other"] = 0
    messages = r.choice([None, {}, {"cache_creation": junk(r, mix)}, {"cache_creation": mix}, {"cache_creation": mix}])
    responses = {
        key: junk(r, value) for key, value in
        (("cached_tokens", read), ("reasoning_tokens", r.randint(0, completion))) if r.random() < 0.85
    } if r.random() < 0.9 else None
    return usage if r.random() > 0.03 else r.choice([None, {}]), messages, responses


def text(r, count):
    home = {
        "flat": None, "reserve": None, "capped": None, "messages": (["/v1/messages"], "anthropic"),
        "chat": (["/v1/chat/completions"], "openai"),
        "responses": (["/v1/responses", "/v1/responses/compact"], "openai"),
    }
    kinds = list(home)
    # Every rate kind, flag, usage shape and evidence shape together.
    shapes = [None, {}]
    for prompt, completion in ((0, 0), (10, 0), (0, 5), (10, 5), (None, 5), (10, "5"), (-1, 5), (True, 5)):
        plain = {"prompt_tokens": prompt, "completion_tokens": completion}
        shapes += [plain, plain | {"total_tokens": 15}, plain | {"total_tokens": None},
                   plain | {"cache_read_input_tokens": 4, "cache_creation_input_tokens": 6,
                            "prompt_tokens_details": {"cached_tokens": 4},
                            "completion_tokens_details": {"reasoning_tokens": 5}}]
    evidence = [
        (None, None), ({}, {}), ({"cache_creation": {FIVE: 6}}, {"cached_tokens": 4}),
        ({"cache_creation": {FIVE: 2, HOUR: 4}}, {"cached_tokens": 11}),
        ({"cache_creation": {FIVE: 2, HOUR: 3}}, {"cached_tokens": 0, "reasoning_tokens": 6}),
        ({"cache_creation": None}, {"cached_tokens": None}),
    ]
    for kind in kinds:
        paths, provider = home[kind] or (TEXT_PATHS[:4], "openai")
        for path in paths:
            for values in ((3, 1, 4, 8, 15), (3, 1, 4, 4, 15), (0, 0, 0, 0, 0)):
                for flags in range(16):
                    for usage in shapes:
                        for messages, responses in evidence:
                            text_case(kind, values, {
                                "path": path, "provider": provider, "stream": bool(flags & 1), "prompt": 12,
                                "completion": 8, "requested": 20,
                            }, {}, {
                                "usage": usage, "unsent": bool(flags & 2), "usage_unverified": bool(flags & 4),
                                "usage_final": bool(flags & 8), "messages_evidence": messages,
                                "responses_evidence": responses,
                            })
    for _ in range(count):
        kind = r.choice(kinds)
        paths, provider = home[kind] or (TEXT_PATHS[:4], r.choice(["openai", "anthropic", "gemini", "azure"]))
        if r.random() < 0.05:
            paths, provider = [*TEXT_PATHS, "/v1/embeddings"], r.choice(["openai", "anthropic", "azure"])
        path = r.choice(paths)
        if kind in ("flat", "reserve", "capped") and path == "/v1/embeddings":
            path = "/v1/messages/count_tokens"  # The policy sends embeddings to the other hook.
        usage, messages, responses = usage_of(r)
        size = r.choice([10, 10**6, 1 << 50, MASK])
        bound = {}
        if r.random() < 0.15:
            bound = r.choice([
                {"unbounded": True}, {"images": 1}, {"images": 2, "low_detail_images": 1, "image_dims": ((1000, 900), None)}, {"pdf_pages": (None,)}, {"audio_seconds": (1.0,)},
                {"audio_tokens": 3}, {"audio_out": True}, {"cache_writes": True},
            ])
        values = [rate(r) for _ in range(5)]
        if r.random() < 0.3:
            values[3] = values[2]
        outcome = {
            "usage": usage, "unsent": r.random() < 0.05, "usage_unverified": r.random() < 0.1,
            "usage_final": r.random() < 0.8, "messages_evidence": messages, "responses_evidence": responses,
        }
        if r.random() < 0.1:
            outcome["delivered"] = r.randint(0, 100)
            outcome["usage"] = {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
            if r.random() < 0.8:
                outcome["usage"]["prompt_tokens_details"] = {"cached_tokens": 0}
        text_case(kind, values, {
            "path": path, "provider": provider, "stream": r.random() < 0.5, "prompt": r.randint(0, size),
            "completion": r.randint(0, size), "requested": r.choice([None, r.randint(1, size), r.randint(1, 99)]),
        }, bound, outcome, priced=r.random() > 0.02, extent={
            "input": r.randint(0, size), "choices": r.choice([1, 1, 1, 2, None]),
            "most": [r.choice([1 << 24, r.randint(1 << 17, 1 << 24)]) for _ in range(2)],
        })


def units(r, count):
    def whole(value):
        fits = isinstance(value, Decimal) and value.is_finite() and value == value.to_integral_value()
        return int(value) if fits and 0 <= value <= MASK else "other"

    for _ in range(count):
        path = r.choice([*UNIT_PATHS[:2], *UNIT_PATHS])
        provider = r.choice(["openai", "openai", "elevenlabs", "voyage"])
        natural = "characters" if path == "/v1/audio/speech" else "tokens"
        unit = natural if r.random() < 0.95 else r.choice(["tokens", "characters", "pages"])
        n = r.choice([0, 1, r.randint(1, 50), r.randint(1, 50), r.randint(1, 50_000), 40_000, 40_001, MASK])
        amount = Decimal(n)
        if r.random() < 0.05:
            amount = r.choice([Decimal("1.5"), Decimal("NaN"), Decimal("Infinity"), Decimal(-3), Decimal("2E+3")])
        length, strict = r.randint(0, 10**6), r.random() < 0.5
        call = unit_execution.UnitCall(path, "alias", provider, "model", unit, amount, None, input_ceiling=length)
        prompt = r.choice([n, n, n, 0, r.randint(0, 50)])
        actual = Decimal(prompt) if natural == "tokens" else amount

        def pick(value, *others):
            return value if r.random() > 0.05 else r.choice(others)

        outcome = unit_execution.UnitOutcome(
            r.choice(["complete"] * 6 + ["failed", "interrupted"]), r.choice([200] * 6 + [None, 199, 299, 300, 500]),
            pick(actual, None, Decimal("1.5"), Decimal("NaN"), Decimal(-1), actual + 1 if actual.is_finite() else None),
            pick(prompt, None, True, -1, 1.0), r.choice([None, 0, pick(0, 1, False, -1)]),
            pick(prompt, None, prompt + 1, True), pick(None, 1), r.random() < 0.05,
            r.choice([None, None, 0, 3]), r.random() < 0.05,
        )
        most = plausible.embedding_ceiling(n)
        if path == "/v1/embeddings" and not outcome.unsent and any(type(c) is int and c > most for c in (outcome.prompt_tokens, outcome.completion_tokens, outcome.total_tokens)):
            outcome = dataclasses.replace(outcome, usage_unverified=True, implausible=True)
        price, priced, store = rate(r), r.random() > 0.03, Store()
        key = {(provider, "model"): price} if priced else {}
        speech = path == "/v1/audio/speech"
        admit = budget_policy.priced_hooks(
            {"client": store}, {}, {} if speech else key, lambda _: "id", speech_prices=key if speech else {},
            strict_embeddings=frozenset(key) if strict else frozenset())[1]
        emit({
            "path": path, "provider": provider, "unit": unit, "amount": whole(amount), "price": str(price),
            "priced": priced, "strict": strict, "input": length, "most": most,
            "outcome": {
                "state": outcome.state, "status": outcome.status, "unsent": outcome.unsent,
                "usage_unverified": outcome.usage_unverified,
                "actual": None if outcome.actual_quantity is None else whole(outcome.actual_quantity),
                "prompt": outcome.prompt_tokens, "completion": outcome.completion_tokens,
                "total": outcome.total_tokens, "search": outcome.search_units,
                "local": outcome.local_embedding_tokens,
            },
            **admission(admit, store, call, outcome),
        })


# Decoded JSON


def nodes(value, found):
    if isinstance(value, (dict, list)):
        found.append(value)
        for item in value.values() if isinstance(value, dict) else value:
            nodes(item, found)
    return found


def mutate(r, value, atoms, keys):
    """Replace, remove or add something at a random place."""
    for _ in range(r.choice([0, 0, 1, 1, 2, 3])):
        target = r.choice(nodes(value, []))
        fresh = json.loads(json.dumps(r.choice(atoms)))
        if isinstance(target, dict):
            key = r.choice([*target, *target, r.choice(keys)])
            if key in target and r.random() < 0.3:
                del target[key]
            else:
                target[key] = fresh
        elif target and r.random() < 0.7:
            target[r.randrange(len(target))] = fresh
        else:
            target.append(fresh)
    return value


NAMES = ["a", "b", "get_weather", "Z-9", "x" * 64]
ODD_NAMES = ["", "a b", "é", "x" * 65, "a\n", "none", "auto"]
ATOMS = [None, True, 0, 1.5, "", " ", "\x1c", "a", "b", "function", "assistant", "tool", "required", "any", "none",
         "auto", "tool_calls", "function_call", [], {}, {"type": "any"}, {"type": "required"}, {"type": "auto"}]
KEYS = ["functions", "function_call", "tools", "messages", "tool_choice", "tool_calls", "error", "delta", "name", "id",
        "type", "role", "finish_reason", "content"]


def call_of(r, number):
    return {"id": f"c{number if r.random() < 0.95 else 0}", "type": "function",
            "function": {"name": r.choice(NAMES[:3]), "arguments": "{}"}}


def tools(r, count):
    for _ in range(count):
        raw = {alias: r.sample(NAMES, r.randint(0, 4)) for alias in r.sample(["m1", "m2", "m3"], r.randint(0, 3))}
        if r.random() < 0.4:
            raw = mutate(r, raw, [*NAMES, *ODD_NAMES, None, 1, []], ["m1", "m4"])
        if r.random() < 0.05:
            raw = r.choice([None, [], "x", 1])
        try:
            rules = tool_permissions.compile_tool_allowlists(raw, aliases=["m1", "m2", "m3"])
            rules = {alias: sorted(names) for alias, names in rules.items()}
        except ValueError as exc:
            rules = str(exc)

        allowed = frozenset(r.sample(NAMES[:3], r.choice([1, 2, 3, 3, 3])))
        body = {"model": "m", "messages": []}
        if r.random() < 0.9:
            body["tools"] = [{"type": "function", "function": {"name": name, "parameters": {}}}
                             for name in r.sample(sorted(allowed), r.randint(0, len(allowed)))]
        number = 0
        for _ in range(r.randint(0, 3)):
            body["messages"].append({"role": r.choice(["user", "system", "developer"]), "content": "x"})
            if r.random() < 0.6:
                calls = []
                for _ in range(r.randint(1, 3)):
                    number += 1
                    calls.append(call_of(r, number))
                body["messages"].append({"role": "assistant", "content": None, "tool_calls": calls})
                for call in calls:
                    if r.random() < 0.9:
                        reply = {"role": "tool", "tool_call_id": call["id"], "content": "ok"}
                        if r.random() < 0.3:
                            reply["name"] = call["function"]["name"] if r.random() < 0.8 else "b"
                        body["messages"].append(reply)
        if r.random() < 0.6:
            name = r.choice([*NAMES[:3], *ODD_NAMES])
            body["tool_choice"] = r.choice([
                "auto", "none", "required", "any", None, {"type": "required"}, {"type": "any"}, {"type": "auto"},
                {"type": "any", "x": 1}, {"type": "function", "function": {"name": name}},
                {"type": "function", "function": {"name": name}}, {"type": "function", "name": name},
                {"type": "function", "function": {"name": name, "x": 1}},
                {"type": "function", "function": {"name": name}, "x": 1},
            ])
        body = mutate(r, body, ATOMS, KEYS)
        try:
            callable_ = sorted(tool_permissions.request_tools(body, allowed))
        except tool_permissions.ToolPermissionError:
            callable_ = None

        reply = {"choices": []}
        for _ in range(r.choice([1, 1, 2, 0])):
            message = {"role": "assistant", "content": "hi"}
            reason = "stop"
            if r.random() < 0.7:
                message["tool_calls"] = [call_of(r, i + 1) for i in range(r.randint(0, 3))]
                reason = "tool_calls"
            reply["choices"].append({"message": message, "finish_reason": reason})
        reply = mutate(r, reply, ATOMS, KEYS)
        try:
            tool_permissions.check_response_tools(reply, allowed)
            passed = True
        except tool_permissions.ToolPermissionError:
            passed = False
        emit({"raw": raw, "rules": rules, "allowed": sorted(allowed), "body": body, "callable": callable_,
              "reply": reply, "passed": passed})


def state(r, count):
    atoms = [None, True, False, 0, 0.0, 1, "", "id", [], {}, "thinking", "redacted_thinking", "assistant", "custom",
             "compaction", "reasoning", "x__thought__", "x__thought__s", "__thought__", {"file_id": "f"}, {"id": "a"},
             {"type": "thinking", "signature": "s"}, {"thought_signature": "s"}, {"thought_signatures": ["s"]},
             [{"file_id": "f"}], {"type": "redacted_thinking", "data": "d"}]
    keys = ["previous_response_id", "conversation", "previous_interaction_id", "container", "id", "skills", "source",
            "content", "file_id", "file", "audio", "thinking_blocks", "provider_specific_fields", "signature",
            "thought_signature", "thought_signatures", "annotations", "type", "role", "function"]
    paths = [*TEXT_PATHS, "/v1/embeddings"]
    for _ in range(count):
        path = r.choice(paths)
        body = {
            "container": {"skills": [{"type": "custom", "skill_id": None}, {"type": "anthropic", "skill_id": "x"}]},
            "messages": [
                {"role": "user", "content": [
                    {"type": "image", "source": {"type": "base64", "data": "x"}},
                    {"type": "tool_result", "content": [{"type": "text", "text": "x"}]},
                    {"type": "file", "file": {"file_data": "x"}}]},
                {"role": "assistant", "content": [{"type": "tool_use", "input": {"file_id": "mine"}}],
                 "thinking_blocks": [{"type": "thinking", "thinking": "x"}], "provider_specific_fields": {},
                 "tool_calls": [{"id": "x", "function": {"name": "f", "provider_specific_fields": {}},
                                 "provider_specific_fields": {}}]},
            ],
            "input": [{"type": "message", "content": [{"type": "output_text", "annotations": [{"title": "t"}]}]}],
        }
        body = mutate(r, body, atoms, keys)
        emit({"path": path, "body": body, "result": deployment_state.requires_single_deployment(path, body)})


# Estimates


def estimates(r, count):
    for _ in range(count):
        top = r.choice([10, 10**6, cost_estimate.MAX_COUNT])
        total = r.randint(0, top)
        body = {"model": r.choice(["gpt", "a b", "  x ", "é", "\U0001f600", "x" * 512])}
        body |= {"input_tokens": total, "output_tokens": r.randint(0, top)}
        if r.random() < 0.5:
            body["cache_read_input_tokens"] = r.randint(0, total)
        if r.random() < 0.5:
            body["cache_creation_input_tokens"] = r.randint(0, total - body.get("cache_read_input_tokens", 0))
        if r.random() < 0.25:
            key = r.choice([*body, "extra", "cache_read_input_tokens"])
            if key in body and r.random() < 0.3:
                del body[key]
            else:
                body[key] = r.choice([None, True, -1, 1.0, 1 << 53, (1 << 53) - 1, 1 << 80, "", " ", "x" * 513,
                                      "a\u200b", "\xa0", "a\n", [], {}])
        raw = json.dumps(body)
        if r.random() < 0.02:
            raw = raw.replace(f'"input_tokens": {total},', '"input_tokens": -0,')
        if r.random() < 0.01:
            raw = r.choice(["[]", "null", "1"])
        if r.random() < 0.5:
            units_, places = [r.choice([0, 1, 250, r.randrange(10**9), r.randrange(1 << 128)]) for _ in "io"], r.randint(0, 18)
            pairs = [(units_[0], -places), (units_[1], -places), (units_[0], -places), (units_[0], -places)]
            flat = [str(units_[0]), str(units_[1]), 10**places]
        else:
            flat = None
            span = r.choice([3, 20, 330, 420])
            pairs = [(r.choice([0, 1, r.randrange(10**6), r.randrange(1 << 128)]), r.randint(-span, span)) for _ in range(4)]
            pairs = [pair if i < 2 or r.random() < 0.8 else None for i, pair in enumerate(pairs)]
        rates = cost_estimate.QuoteRates(*(None if p is None else Decimal(f"{p[0]}e{p[1]}") for p in pairs))
        case = {"raw": raw, "flat": flat, "pairs": [p and [str(p[0]), p[1]] for p in pairs]}
        try:
            shown = [[k, repr(v)] for k, v in cost_estimate.token_rates(rates).items() if v is not None]
        except cost_estimate.UnpricedEstimate:
            shown = []
        try:
            quote = cost_estimate.estimate(cost_estimate.parse_estimate(json.loads(raw)), rates)
            result = [[k, None if v is None else repr(v) if type(v) is float else v] for k, v in quote.items()]
        except cost_estimate.InvalidEstimate as exc:
            result = {"invalid": str(exc)}
        except cost_estimate.UnpricedEstimate as exc:
            result = {"unpriced": str(exc)}
        emit(case | {"shown": shown, "result": result})


def printable(r, count):
    line = ""
    for code in range(sys.maxunicode + 1):
        if not 0xD800 <= code <= 0xDFFF:
            line += "1" if chr(code).isprintable() else "0"
    emit(line)


# Evidence


def evidence(r, count):
    base58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"

    def identifier(provider):
        long = "req_" + "".join(r.choices("0123456789abcdef", k=32))
        short = "req_01" + "".join(r.choices(base58, k=22))
        value = long if (provider == "openai") == (r.random() < 0.9) else short
        if r.random() < 0.1:
            at = r.randrange(len(value))
            value = value[:at] + r.choice(["", "0", "O", "l", "G", "-", "aa", " "]) + value[at + 1:]
        return value

    async def play():
        for _ in range(count):
            context = budget_evidence.capture()
            current = context.__enter__()
            used, ops = [], []
            route = r.choice(list(budget_evidence._ROUTES) + [("azure", "/v1/responses"), ("openai", "/v1/messages")])
            order = r.choice([["bind", "sent", "observe", "match"], ["bind", "arm", "sent", "observe", "take", "match"]])
            order += r.choices(["bind", "sent", "observe", "match", "arm", "take", "refusal"], k=r.choice([0, 0, 1, 3]))
            if r.random() < 0.1:
                r.shuffle(order)
            error_context._secrets.set(())
            for name in order:
                op = {"op": name}
                if name == "bind":
                    attempt = r.choice(["one", "one", "two"])
                    call = type("Call", (), {"provider": route[0], "path": route[1]})
                    budget_evidence.bind(attempt, call)
                    op |= {"attempt": attempt, "provider": route[0], "path": route[1]}
                elif name == "sent":
                    budget_evidence.sent()
                elif name == "observe":
                    url = budget_evidence._ROUTES.get(route, "https://api.openai.com/v1/responses")
                    if r.random() < 0.05:
                        url = r.choice([url + "/", url + "?a=1", "https://example.com/v1/messages"])
                    own = budget_evidence._HEADERS.get(route[0], "x-request-id")
                    value = identifier(route[0])
                    headers = [("content-type", "x"), (r.choice([own, own, own.upper(), "request-id"]), value)]
                    if r.random() < 0.1:
                        headers.append((r.choice([own, "request-id"]), identifier(route[0])))
                    at = r.randrange(max(1, len(value) - 9))
                    secrets = r.choice([
                        [], ["sk-" + "q" * 20], ["sk-" + "q" * 20], ["", "sk-abcdefgh.ijklmnop"],
                        ["zz" + value[at:at + 8].upper() + "zz"], ["zz" + value[at:at + 7] + "~~"],
                        [value[at:at + r.randint(1, 9)]], ["\u212a" + "x" * 9],
                    ])
                    for secret in secrets:  # The transport registers the same credentials.
                        error_context.remember_secret(secret)
                    budget_evidence.observe(httpx.URL(url), httpx.Headers(headers), secrets=tuple(secrets))
                    op |= {"url": url, "headers": headers, "secrets": secrets}
                elif name == "match":
                    attempt = r.choice(["one", "one", "two"])
                    op |= {"attempt": attempt, "result": current.match(attempt)}
                elif name == "arm":
                    async def save(*match):
                        used.append(match)
                    current.stream_checkpoint = save
                elif name == "take":
                    used.clear()
                    await current.checkpoint_stream()
                    op |= {"result": used[0] if used else None, "saved": current.checkpointed}
                else:
                    status, upstream = r.choice([None, 400, 400, 400, 429, 500]), r.random() < 0.2
                    error = errors.GatewayError(status, "x", upstream=upstream)
                    if r.random() < 0.2:
                        error.usage = {"prompt_tokens": 1}
                    op |= {"status": status, "upstream": upstream, "usage": error.usage is not None,
                           "result": budget_evidence.local_refusal(error)}
                ops.append(op)
            context.__exit__(None, None, None)
            emit(ops)

    asyncio.run(play())


if __name__ == "__main__":
    mode, seed, size = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    with contextlib.suppress(BrokenPipeError):
        globals()[mode](random.Random(f"{mode}:{seed}"), size)
        emit("done")
        sys.stdout.flush()
