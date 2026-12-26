"""Smallest useful Python proxy. No policy, validation, accounting or error handling."""
import os, aiohttp, msgspec
_s=None
_d=msgspec.json.Decoder(); _e=msgspec.json.Encoder()
TOKEN=("Bearer "+os.environ.get("BENCH_TOKEN","")).encode()
async def app(scope, receive, send):
    global _s
    if scope["type"]=="lifespan":
        while True:
            m=await receive()
            if m["type"].endswith("startup"):
                _s=aiohttp.ClientSession(connector=aiohttp.TCPConnector(limit=0),auto_decompress=False)
                await send({"type":"lifespan.startup.complete"})
            else:
                await _s.close(); await send({"type":"lifespan.shutdown.complete"}); return
    parts=[]
    while True:
        m=await receive(); parts.append(m.get("body",b""))
        if not m.get("more_body"): break
    if dict(scope["headers"]).get(b"authorization")!=TOKEN:
        await send({"type":"http.response.start","status":401,"headers":[(b"content-length",b"0")]})
        await send({"type":"http.response.body","body":b""}); return
    body=_d.decode(b"".join(parts)); body["model"]="gpt-4o-mini"
    async with _s.post("http://127.0.0.1:8000/v1/chat/completions",data=_e.encode(body),
        headers={"authorization":"Bearer synthetic-provider","content-type":"application/json"}) as r:
        raw=await r.read(); reply=_d.decode(raw); reply["model"]="gpt-4o-mini"; out=_e.encode(reply)
        await send({"type":"http.response.start","status":r.status,"headers":[(b"content-type",b"application/json"),(b"content-length",str(len(out)).encode())]})
        await send({"type":"http.response.body","body":out})
