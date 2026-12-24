"""Load the bundled provider catalog without making a network request."""

import json
import logging
from pathlib import Path
from typing import Any

PATH = Path(__file__).parent / "routing" / "provider_catalog.json"
logger = logging.getLogger(__name__)


def read_snapshot(path: Path = PATH) -> dict[str, Any]:
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        logger.warning("%s unavailable (%s); no provider-catalog models", path.name, exc)
        return {}
    return raw if isinstance(raw, dict) else {}
