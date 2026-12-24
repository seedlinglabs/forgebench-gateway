"""Request-local redaction and failure evidence shared by gateway entry points."""

import contextvars

# Adapters can register credentials that do not match common key patterns.
_secrets: contextvars.ContextVar[tuple[str, ...]] = contextvars.ContextVar(
    "openai_compatible_secrets", default=()
)

_MIN_FRAGMENT = 8


def _secret_forms(api_key: str) -> list[str]:
    """The key itself plus fragments a vendor error might echo: first/last 8
    characters of a long key and the parts of a dotted ``id.secret`` key."""
    forms = {api_key}
    if len(api_key) >= 2 * _MIN_FRAGMENT:
        forms.update((api_key[:_MIN_FRAGMENT], api_key[-_MIN_FRAGMENT:]))
    forms.update(part for part in api_key.split(".") if len(part) >= _MIN_FRAGMENT)
    return [f for f in forms if len(f) >= 4]


def remember_secret(api_key: str) -> None:
    if not api_key:
        return
    current = _secrets.get()
    _secrets.set(tuple(dict.fromkeys((*current, *_secret_forms(api_key)))))


def redact(text: str) -> str:
    """Mask registered credentials longest first so fragments never split a key."""
    for secret in sorted(_secrets.get(), key=len, reverse=True):
        text = text.replace(secret, "***")
    return text


# Child tasks inherit the same mutable evidence for the current call.
_GOVERNED_CALL: contextvars.ContextVar[dict | None] = contextvars.ContextVar(
    "gateway_call", default=None
)


def note_provider_failure() -> None:
    """Record a provider error if the caller tracks failure attribution."""
    call = _GOVERNED_CALL.get()
    if call is not None:
        call["provider_failed"] = True


def note_our_failure() -> None:
    """Record a local failure, which takes precedence over provider errors."""
    call = _GOVERNED_CALL.get()
    if call is not None:
        call["our_failure"] = True
