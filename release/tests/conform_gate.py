"""Run the unchanged release binary from a lab CONFIG.json of blood/SPEC.md, for blood/conform/conform.py.

    GATEWAY="/rel/forgebench-gateway-linux-arm64" python conform_gate.py CONFIG.json

A release build sends provider requests only over TLS to the provider's own name. So this writes the key database and
policy.json that an operator would have, and gives the gateway an outbound proxy (HTTPS_PROXY) and a private CA
(SSL_CERT_FILE). The proxy ends TLS and passes the bytes to the suite's mock provider. Nothing in the gateway is replaced.
"""
import asyncio, json, os, shlex, signal, ssl, subprocess, sys, tempfile, time
from pathlib import Path
from uuid import uuid4

TLS = Path("/tmp/conform-tls")


def certificates():
    if (TLS / "done").exists(): return
    TLS.mkdir(exist_ok=True); run = lambda *a: subprocess.run(a, check=True, capture_output=True, cwd=TLS); ec = ("-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes")
    run("openssl", "req", "-x509", *ec, "-keyout", "ca.key", "-out", "ca.pem", "-subj", "/CN=test ca", "-days", "2", "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign")
    run("openssl", "req", *ec, "-keyout", "leaf.key", "-out", "leaf.csr", "-subj", "/CN=lab")
    (TLS / "ext").write_text("subjectAltName=DNS:api.openai.com,DNS:api.anthropic.com\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n")
    run("openssl", "x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", "leaf.pem", "-days", "2", "-extfile", "ext"); (TLS / "done").touch()


async def proxy(sock, upstream, parent):
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); context.load_cert_chain(TLS / "leaf.pem", TLS / "leaf.key"); host, _, port = upstream.removeprefix("http://").rpartition(":")
    async def pump(reader, writer, far):
        try:
            while data := await reader.read(262144): writer.write(data); await writer.drain()
            writer.close()  # A clean end stays one: this sends the TLS close message.
        except (OSError, ssl.SSLError): writer.transport.abort(); far.transport.abort()
    async def serve(reader, writer):
        try: line = await reader.readuntil(b"\r\n\r\n")
        except (OSError, asyncio.IncompleteReadError): writer.close(); return
        assert line.startswith((b"CONNECT api.openai.com:443 ", b"CONNECT api.anthropic.com:443 ")), line
        try: up, down = await asyncio.open_connection(host, int(port))
        except OSError: writer.write(b"HTTP/1.1 502 no upstream\r\ncontent-length: 0\r\n\r\n"); writer.close(); return
        try: writer.write(b"HTTP/1.1 200 OK\r\n\r\n"); await writer.drain(); await writer.start_tls(context)
        except (OSError, ssl.SSLError): down.close(); return
        await asyncio.gather(pump(reader, down, writer), pump(up, writer, down))
    server = await asyncio.start_server(serve, sock=sock, backlog=2048)
    while os.getppid() == parent: await asyncio.sleep(.2)
    server.close()


def main(path):
    import socket
    from forgebench_gateway.gateway_core.client_keys import ClientAccess
    from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys, _grants
    c = json.loads(Path(path).read_text()); root = Path(tempfile.mkdtemp(prefix="conform-op-")); certificates()
    keys = SQLiteClientKeys(root / "keys.db")
    for k in c["keys"]:
        a = ClientAccess(k["client"], frozenset(k["models"]), frozenset(k["operations"]), k["expires_at"])
        with keys._write() as db: db.execute("INSERT INTO client_keys VALUES (?, ?, ?, ?, ?, ?, 0)", (uuid4().hex, bytes.fromhex(k["sha256"]), a.client_id, *_grants(a)))
    price = {"reserve_max_output": True, **c["price"]}; prices = {}
    for m in c["models"].values(): prices.setdefault(m["family"], {})[m["model"]] = {"text": price}
    limits = lambda kind: {k[len(kind) + 1:]: v for k, v in c["limits"].items() if k.startswith(kind + ":")}
    policy = root / "policy.json"
    policy.write_text(json.dumps({"version": 1, "key_db": str(root / "keys.db"), "valkey_budget_namespace": c["namespace"], "client_budgets": limits("client"), "client_teams": c["team"], "team_budgets": limits("team"), "model_prices": prices})); policy.chmod(0o600)
    s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind(("127.0.0.1", 0)); upstream, me = c["upstream"], os.getpid()
    if os.fork() == 0: signal.signal(signal.SIGTERM, signal.SIG_IGN); asyncio.run(proxy(s, upstream, me)); os._exit(0)
    env = {k: os.environ[k] for k in ("PATH", "HOME") if k in os.environ} | {"FORGEBENCH_GATEWAY_POLICY": str(policy), "FORGEBENCH_GATEWAY_BUDGET_URL": f"redis://{c['valkey']}/0", "FORGEBENCH_GATEWAY_MAX_ATTEMPTS": "1",
        "FORGEBENCH_GATEWAY_MODELS": json.dumps({a: f"{m['family']}/{m['model']}" for a, m in c["models"].items()}), "OPENAI_API_KEY": c["provider_key"], "ANTHROPIC_API_KEY": c["provider_key"],
        "HTTPS_PROXY": f"http://127.0.0.1:{s.getsockname()[1]}", "SSL_CERT_FILE": str(TLS / "ca.pem")}
    host, _, port = c["listen"].rpartition(":"); command = [*shlex.split(os.environ["GATEWAY"]), "serve", "--host", host, "--port", port, "--workers", str(c["workers"]), "--max-body-bytes", str(16 << 20)]
    os.execvpe(command[0], command, env)


if __name__ == "__main__": sys.exit(main(sys.argv[1]))
