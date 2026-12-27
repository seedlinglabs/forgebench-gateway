# HTTP/1.0 TLS server that closes without close_notify, read by the Python gateway's two transports.
import asyncio, ssl, subprocess, tempfile, threading, socket, httpx, aiohttp
d=tempfile.mkdtemp(); c,k=d+'/c',d+'/k'
subprocess.run(['openssl','req','-x509','-newkey','rsa:2048','-nodes','-keyout',k,'-out',c,'-days','2','-subj','/CN=localhost','-addext','subjectAltName=DNS:localhost'],check=True,capture_output=True)
import http.server
class H(http.server.BaseHTTPRequestHandler):
    def do_POST(s):
        s.rfile.read(int(s.headers['content-length'])); s.send_response(200); s.end_headers(); s.wfile.write(b'{"a":1}')
    def log_message(*a): pass
srv=http.server.ThreadingHTTPServer(('127.0.0.1',0),H); x=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); x.load_cert_chain(c,k)
srv.socket=x.wrap_socket(srv.socket,server_side=True); threading.Thread(target=srv.serve_forever,daemon=True).start()
u=f'https://localhost:{srv.server_port}/'; t=ssl.create_default_context(cafile=c)
async def main():
    async with httpx.AsyncClient(verify=t) as h: print('httpx',(await h.post(u,content=b'{}')).text)
    async with aiohttp.ClientSession(connector=aiohttp.TCPConnector(ssl=t)) as h:
        async with h.post(u,data=b'{}') as r: print('aiohttp',await r.text())
asyncio.run(main())
