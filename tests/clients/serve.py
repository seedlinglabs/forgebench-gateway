from __future__ import annotations

import os
import sys

import uvicorn

from forgebench_gateway.standalone import create_app

sys.path.insert(0, os.getcwd())
from tests.clients.mock_provider import reply


def main() -> None:
    port = int(os.environ["FORGEBENCH_CLIENT_PORT"])
    mock = os.environ.get("FORGEBENCH_CLIENT_MOCK") == "1"
    environ = {
        "FORGEBENCH_GATEWAY_MODELS": os.environ["FORGEBENCH_GATEWAY_MODELS"],
        "FORGEBENCH_GATEWAY_TOKEN": os.environ["FORGEBENCH_GATEWAY_TOKEN"],
    }
    for key in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY"):
        if os.environ.get(key):
            environ[key] = os.environ[key]
    app = create_app(environ=environ, mock_provider=reply if mock else None)
    uvicorn.run(app, host="127.0.0.1", port=port, access_log=False, log_level="warning")


if __name__ == "__main__":
    main()
