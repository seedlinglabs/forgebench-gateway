"""Load the same configuration with the Python gateway and describe it. Prints one JSON object."""

import json
import sys

try:
    from forgebench_gateway import standalone
except ModuleNotFoundError as error:
    if error.name != "forgebench_gateway":
        raise
    print(json.dumps({"missing": True}))
    sys.exit()

seen = {}


def record(owner, name, keep):
    original = getattr(owner, name)

    def wrapper(*args, **kwargs):
        result = original(*args, **kwargs)
        seen[name] = keep(result, args)
        return result

    setattr(owner, name, wrapper)


def routes(result, _):
    return [[alias, [[target.family, target.model] for target in getattr(
        route, "targets", (route, *getattr(route, "replicas", ())),
    )]] for alias, route in result[1].items()]


try:
    from forgebench_gateway.gateway_core import valkey_policy, valkey_slots

    record(standalone, "load_routes", routes)
    record(valkey_policy, "ValkeyMinutes", lambda store, _: store._policy)
    record(valkey_policy, "ValkeyIdempotencyStore", lambda store, _: ":".join(store._policy))
    record(valkey_slots.ValkeySlots, "for_policy", lambda store, _: store._policy)
    standalone.from_environment()
    problem = None
except standalone.ConfigurationError as error:
    problem = str(error)
except (OSError, RuntimeError, ValueError, ImportError):
    problem = ""
print(json.dumps({
    "problem": problem, "routes": seen.get("load_routes"), "minutes": seen.get("ValkeyMinutes"),
    "replay": seen.get("ValkeyIdempotencyStore"), "slots": seen.get("for_policy"),
}))
