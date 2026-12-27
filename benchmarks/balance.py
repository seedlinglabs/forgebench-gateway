"""Experiment: spread keep-alive connections evenly over workers. balance.py reuse|deal WORKERS"""
import asyncio, os, signal, socket, sys
import uvicorn

def listener(reuse):
    s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    if reuse: s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
    s.bind(("127.0.0.1", 8080)); s.listen(2048); return s

class Server(uvicorn.Server):
    channel = None
    async def startup(self, sockets=None):
        await super().startup(sockets=sockets)
        if self.channel is None or self.should_exit: return
        loop = asyncio.get_running_loop(); c = self.config; self.channel.setblocking(False); keep = set()
        make = lambda: c.http_protocol_class(config=c, server_state=self.server_state, app_state=self.lifespan.state)
        def ready():
            while True:
                try: _, fds, _, _ = socket.recv_fds(self.channel, 1, 16)
                except BlockingIOError: return
                if not fds: self.should_exit = True; loop.remove_reader(self.channel); return
                for fd in fds:
                    s = socket.socket(fileno=fd); s.setblocking(False); s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    t = loop.create_task(loop.connect_accepted_socket(make, s)); keep.add(t); t.add_done_callback(keep.discard)
        loop.add_reader(self.channel, ready)

def worker(sock, channel):
    s = Server(uvicorn.Config("chat:gateway", factory=True, port=8080, loop="uvloop", http="httptools", access_log=False, log_level="warning", proxy_headers=False, timeout_keep_alive=75))
    s.channel = channel; s.run(sockets=[sock] if sock else [])

mode, n = sys.argv[1], int(sys.argv[2]); pids, chans = [], []
main = listener(False) if mode == "deal" else None
for _ in range(n):
    a, b = socket.socketpair() if main else (None, None)
    if (pid := os.fork()) == 0:
        if main: main.close(); a.close(); [c.close() for c in chans]
        worker(None if main else listener(True), b); os._exit(0)
    pids.append(pid)
    if main: b.close(); chans.append(a)
def stop(*_): [os.kill(p, signal.SIGTERM) for p in pids]; os._exit(0)
signal.signal(signal.SIGTERM, stop)
i = 0
while main:
    c, _ = main.accept(); socket.send_fds(chans[i % n], [b"x"], [c.fileno()]); c.close(); i += 1
os.wait()
