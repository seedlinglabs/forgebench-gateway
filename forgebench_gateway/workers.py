"""Serve the gateway from several worker processes that share one port and one load.

The parent accepts every connection and passes it to a worker over a Unix socket.
It never imports the application. Each worker runs one Uvicorn server. A worker
that has requests waiting for its event loop passes the next one, with its
connection, to a worker that has none.
"""

import argparse
import asyncio
import contextlib
import errno
import gc
import logging
import mmap
import os
import selectors
import signal
import socket
import sys
import time
from collections import deque
from dataclasses import dataclass

WORKERS = "FORGEBENCH_GATEWAY_WORKERS"
DEFAULT_APP = "forgebench_gateway.standalone:from_environment"
log = logging.getLogger("forgebench_gateway.workers")

# One cache line of 64-bit counters per worker. Only the worker writes its line,
# except for STATE and TAKEN, which the parent also sets while the worker is down.
STATE, BEAT, DEPTH, CONNS, BUSY, GOT, TAKEN, FULL = range(LINE := 8)
STARTING, READY, DRAINING = 0, 1, 2

# The first byte of a channel message says what the connection carries.
NEW, REQUEST, IDLE = b"n", b"r", b"i"
MAX_MESSAGE = 64 * 1024
_RECEIVE_FLAGS = getattr(socket, "MSG_CMSG_CLOEXEC", 0)
_BUSY_REPLY = (
    b"HTTP/1.1 503 Service Unavailable\r\nretry-after: 1\r\nconnection: close\r\ncontent-length: 0\r\n\r\n"
)

# A worker with this many requests waiting for their first step passes the next one on.
# Lower values move more connections, and each move costs about 90 us of CPU.
HAND_OVER_AT = 3
TICK = 0.1
STALLED_AFTER = 1.0
MAX_BACKOFF = 30.0
# Seconds a worker may take to start before it counts as stuck.
START_LIMIT = 60.0
# Seconds a stopping worker waits for the rest of a request or TLS handshake that has begun.
FINISH_READING = 2.0


@dataclass(frozen=True)
class Options:
    app: str = DEFAULT_APP
    factory: bool = True
    workers: int = 4
    host: str = "127.0.0.1"
    port: int = 8000
    backlog: int = 2048
    loop: str = "auto"
    http: str = "auto"
    keep_alive: float = 5
    graceful_timeout: float = 20
    settle_timeout: float = 5
    stuck_timeout: float = 60
    proxy_headers: bool = True
    forwarded_allow_ips: str | None = None
    ssl_certfile: str | None = None
    ssl_keyfile: str | None = None
    log_level: str = "info"

    @property
    def kill_after(self) -> float:
        return self.graceful_timeout + self.settle_timeout + 3


class Board:
    """Load counters in shared memory. Every word has one writer, so no lock is needed."""

    def __init__(self, workers: int):
        self.workers = workers
        # Row `workers` of the sent table belongs to the parent. So does the row of stalled workers.
        self.width = -(-workers // LINE) * LINE
        self.stalled = (workers + 1) * LINE
        self.sent = self.stalled + self.width
        # The parent writes this line: 1 to stop, 2 to stop at once.
        self.stop = workers * LINE
        words = self.sent + (workers + 1) * self.width
        self.words = memoryview(mmap.mmap(-1, words * 8)).cast("q")

    def total_sent(self, target: int) -> int:
        words, total = self.words, 0
        for i in range(self.sent + target, self.sent + (self.workers + 1) * self.width, self.width):
            total += words[i]
        return total

    def total_taken(self, target: int) -> int:
        line = target * LINE
        return self.words[line + GOT] + self.words[line + TAKEN]

    def usable(self, target: int) -> bool:
        words, line = self.words, target * LINE
        return words[line + STATE] == READY and not words[line + FULL] and not words[self.stalled + target]

    def queued(self, target: int) -> int:
        return self.total_sent(target) - self.total_taken(target)


class Sender:
    """Send connections to worker channels, and count them on the board."""

    # macOS discards unread bytes of a socket that is only open inside a channel,
    # whenever any Unix socket closes. There, keep a duplicate until it is received.
    keep = sys.platform == "darwin"

    def __init__(self, board: Board, row: int, outboxes: list[socket.socket]):
        self.board, self.outboxes = board, outboxes
        self.row = board.sent + row * board.width
        self.kept: list[tuple[int, int, int]] = []

    def send(self, target: int, message: bytes, fd: int) -> bool:
        """Return False if the channel is full or descriptors are scarce."""
        kept = -1
        try:
            if self.keep:
                kept = os.dup(fd)
            socket.send_fds(self.outboxes[target], [message], [fd])
        except OSError:
            if kept >= 0:
                os.close(kept)
            return False
        self.board.words[self.row + target] += 1
        if self.keep:
            self.kept.append((target, self.board.total_sent(target), kept))
        return True

    def release(self) -> None:
        waiting = []
        for item in self.kept:
            if self.board.total_taken(item[0]) < item[1]:
                waiting.append(item)
            else:
                os.close(item[2])
        self.kept = waiting


def _channel() -> tuple[socket.socket, socket.socket]:
    """A message channel with many senders. It outlives the worker that reads it."""
    # Linux limits a datagram queue to a few messages. macOS has no SEQPACKET.
    kind = socket.SOCK_SEQPACKET if sys.platform == "linux" else socket.SOCK_DGRAM
    receiver, sender = socket.socketpair(socket.AF_UNIX, kind)
    for end, option in ((sender, socket.SO_SNDBUF), (receiver, socket.SO_RCVBUF)):
        end.setblocking(False)
        with contextlib.suppress(OSError):
            end.setsockopt(socket.SOL_SOCKET, option, 1 << 20)
    return receiver, sender


def _has_spare_fd(sock: socket.socket) -> bool:
    """Receiving with no free descriptor would silently drop the connection."""
    try:
        fd = os.dup(sock.fileno())
    except OSError:
        return False
    os.close(fd)
    limit = _fd_limit()
    return fd < limit - min(64, limit // 8)


def _fd_limit() -> int:
    import resource

    soft = resource.getrlimit(resource.RLIMIT_NOFILE)[0]
    return sys.maxsize if soft == resource.RLIM_INFINITY else soft


def reserve_descriptors(most: int = 65536) -> None:
    """Grow this process's descriptor table once, before it serves.

    Linux doubles the table when descriptor 64, 128, 256 and so on is opened. In a
    process with threads, that open waits for every CPU (synchronize_rcu), so the event
    loop stands still for 5 to 20 ms or more. The table never shrinks. An entry takes 8 bytes.
    """
    # Windows has neither fcntl nor resource, and no such table.
    with contextlib.suppress(ImportError, OSError):
        import fcntl

        with open(os.devnull) as file:
            os.close(fcntl.fcntl(file.fileno(), fcntl.F_DUPFD_CLOEXEC, min(_fd_limit(), most) - 1))


def _receive(channel: socket.socket) -> tuple[bytes, socket.socket | None] | None:
    """Return the next message, or None when the channel is empty."""
    try:
        message, fds, _, _ = socket.recv_fds(channel, MAX_MESSAGE + 1, 1, _RECEIVE_FLAGS)
    except (BlockingIOError, InterruptedError):
        return None
    if not fds:
        log.error("A connection was lost because no file descriptor was free")
        return message, None
    if not _RECEIVE_FLAGS:
        os.set_inheritable(fds[0], False)
    return message, socket.socket(fileno=fds[0])


# Worker process


def _balanced(base: type, worker: "WorkerServer") -> type:
    """Extend a Uvicorn protocol so that a connection can move between requests."""
    import h11
    from uvicorn.protocols.http.h11_impl import H11Protocol

    words, depth, conns = worker.board.words, worker.line + DEPTH, worker.line + CONNS
    state = worker.line + STATE

    class Balanced(base):
        # Idle: the last response is complete and no byte of another request was read.
        idle = True
        used = False
        partial = False
        # A connection that has not sent a request yet has no keep-alive timer.
        fresh = True
        message = NEW

        def connection_made(self, transport):
            super().connection_made(transport)
            words[conns] = len(self.connections)
            self.fresh = self.message[:1] == NEW
            if self.message[:1] == IDLE:
                self.timeout_keep_alive_task = self.loop.call_later(
                    self.timeout_keep_alive, self.timeout_keep_alive_handler
                )
            elif self.message[:1] == REQUEST:
                self.start(self.message[1:])
            self.message = b""

        def connection_lost(self, exc):
            super().connection_lost(exc)
            words[conns] = len(self.connections)

        def data_received(self, data):
            if not self.idle:
                return super().data_received(data)
            if words[depth] >= HAND_OVER_AT and worker.hand_over(self, data):
                return
            if words[state] == DRAINING and len(data) < MAX_MESSAGE and worker.pass_on(self, REQUEST + data):
                return
            self.start(data)

        def start(self, data):
            self.idle = self.fresh = False
            self.used = True
            words[depth] += 1
            try:
                super().data_received(data)
            finally:
                # Runs right after the first step of the request that was just queued.
                self.loop.call_soon(step_done)

        def on_response_complete(self):
            super().on_response_complete()
            self.idle = self.between_requests()

    class HttpTools(Balanced):
        def on_message_begin(self):
            self.partial = True
            super().on_message_begin()

        def on_message_complete(self):
            self.partial = False
            super().on_message_complete()

        def between_requests(self):
            return not self.partial and not self.pipeline and self.cycle.response_complete

    class H11(Balanced):
        def between_requests(self):
            conn = self.conn
            return conn.our_state is conn.their_state is h11.IDLE and not conn.trailing_data[0]

    def step_done():
        words[depth] -= 1

    return H11 if issubclass(base, H11Protocol) else HttpTools


def _worker_server():
    import uvicorn

    class WorkerServer(uvicorn.Server):
        def __init__(self, config, options, index, board, inbox, outboxes, control):
            super().__init__(config)
            self.options, self.index, self.board = options, index, board
            self.inbox, self.control = inbox, control
            self.sender = Sender(board, index, outboxes)
            self.line = index * LINE
            self.attaching = set()
            self.closed = False
            self.cpu, self.wall, self.busy = time.process_time(), time.monotonic(), 0.0
            self.others = [(i, i * LINE) for i in (*range(index + 1, board.workers), *range(index))]

        @contextlib.contextmanager
        def capture_signals(self):
            # The parent turns Ctrl+C into one orderly stop for every worker.
            signal.signal(signal.SIGINT, signal.SIG_IGN)
            signal.signal(signal.SIGTERM, self.handle_exit)
            signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGTERM, signal.SIGINT})
            yield

        def handle_exit(self, sig, frame):
            # A service manager may signal this process as well as the parent. Only the
            # parent knows whether that is a second stop.
            self.force_exit = self.board.words[self.board.stop] > 1
            self.should_exit = True

        async def _serve(self, sockets=None):
            self.config.load()
            self.config.http_protocol_class = _balanced(self.config.http_protocol_class, self)
            await super()._serve(sockets)

        async def startup(self, sockets=None):
            await super().startup(sockets=sockets)
            if self.lifespan.should_exit:
                return
            # The provider catalog and modules live as long as the worker. Leave them
            # out of later collections, which otherwise pause every request for 20 ms or more.
            gc.collect()
            gc.freeze()
            loop = asyncio.get_running_loop()
            loop.add_reader(self.inbox, self.receive)
            loop.add_reader(self.control, self.parent_gone)
            self.board.words[self.line + STATE] = READY
            with contextlib.suppress(OSError):
                # If the parent has gone, the control reader stops this worker.
                self.control.send(b"r")
            if self.should_exit:
                # Stopped while starting. Uvicorn would skip the application's shutdown.
                await self.shutdown()

        def parent_gone(self):
            asyncio.get_running_loop().remove_reader(self.control)
            self.should_exit = True

        def receive(self):
            loop, words = asyncio.get_running_loop(), self.board.words
            for _ in range(32):
                if not _has_spare_fd(self.inbox):
                    words[self.line + FULL] = 1
                    loop.remove_reader(self.inbox)
                    loop.call_later(TICK, self.resume)
                    return
                if (item := _receive(self.inbox)) is None:
                    return
                words[self.line + GOT] += 1
                message, sock = item
                if sock is None:
                    continue
                sock.setblocking(False)
                task = loop.create_task(self.attach(message, sock))
                self.attaching.add(task)
                task.add_done_callback(self.attaching.discard)

        def resume(self):
            if self.closed:
                return
            self.board.words[self.line + FULL] = 0
            asyncio.get_running_loop().add_reader(self.inbox, self.receive)

        async def attach(self, message, sock):
            def protocol():
                made = self.config.http_protocol_class(
                    config=self.config, server_state=self.server_state, app_state=self.lifespan.state,
                )
                made.message = message
                return made

            try:
                await asyncio.get_running_loop().connect_accepted_socket(protocol, sock, ssl=self.config.ssl)
            except (OSError, ConnectionError, TimeoutError) as exc:
                # The client left early or failed the TLS handshake.
                sock.close()
                log.debug("Connection not attached: %s", type(exc).__name__)

        def hand_over(self, protocol, data):
            """Pass a request that has just arrived to a worker with less waiting work."""
            if not self.others or len(data) >= MAX_MESSAGE:
                return False
            words, others = self.board.words, self.others
            # Rotate, so that equal workers take turns. Look at four at most.
            others.append(others.pop(0))
            low, target = words[self.line + DEPTH] - HAND_OVER_AT + 1, None
            for i, line in others[:4]:
                if self.board.usable(i):
                    load = words[line + DEPTH] + self.board.queued(i)
                    if load < low:
                        low, target = load, i
                        if load <= 0:
                            break
            return target is not None and self.move(protocol, target, REQUEST + data)

        def move(self, protocol, target, message):
            transport = protocol.transport
            if (
                protocol.scheme != "http" or self.board.words[self.board.stop]
                or transport.is_closing() or transport.get_write_buffer_size()
            ):
                return False
            if not self.sender.send(target, message, transport.get_extra_info("socket").fileno()):
                return False
            # The receiver holds a duplicate, so closing this one sends nothing to the client.
            protocol.idle = False
            transport.pause_reading()
            protocol.connections.discard(protocol)
            transport.close()
            return True

        async def on_tick(self, counter):
            words, now, cpu = self.board.words, time.monotonic(), time.process_time()
            words[self.line + BEAT] += 1
            if now > self.wall:
                self.busy += 0.3 * ((cpu - self.cpu) / (now - self.wall) - self.busy)
                self.cpu, self.wall = cpu, now
                words[self.line + BUSY] = int(self.busy * 1000)
            self.even_out()
            self.sender.release()
            return await super().on_tick(counter)

        def even_out(self):
            words = self.board.words
            ready = [(words[line + BUSY], i) for i, line in self.others if self.board.usable(i)]
            used = [c for c in self.server_state.connections if getattr(c, "used", False)]
            if ready and used:
                low, target = min(ready)
                mine = self.busy * 1000
                average = (sum(b for b, _ in ready) + mine) / (len(ready) + 1)
                if mine - low > 80 and mine > average:
                    count = int(len(used) * (mine - average) / mine / 2) or 1
                    for c in [c for c in used if c.idle][:count]:
                        self.move(c, target, IDLE)
            for c in used:
                c.used = False

        async def shutdown(self, sockets=None):
            words, state, loop = self.board.words, self.server_state, asyncio.get_running_loop()
            words[self.line + STATE] = DRAINING
            start, told = loop.time(), set()
            while not self.force_exit:
                elapsed = loop.time() - start
                self.receive()
                for c in list(state.connections - told):
                    idle = getattr(c, "idle", False)
                    if idle and self.pass_on(c, NEW if c.fresh else IDLE):
                        continue
                    # A connection that was just accepted may have a request on its way.
                    # Of another, perhaps only the first bytes have arrived.
                    wait = 0.3 if idle else FINISH_READING
                    unanswered = c.fresh if idle else hasattr(c, "idle") and (
                        c.cycle is None or c.cycle.response_complete
                    )
                    # Uvicorn would close it after its response, without telling the client,
                    # which may already have sent another request. Pass it on instead.
                    movable = hasattr(c, "idle") and not idle and self.can_move(c)
                    if movable and elapsed <= self.options.graceful_timeout / 2:
                        continue
                    if not unanswered or elapsed > wait:
                        told.add(c)
                        c.shutdown()
                words[self.line + BEAT] += 1
                if not (state.connections or state.tasks or self.attaching and elapsed <= FINISH_READING):
                    break
                if elapsed > self.options.graceful_timeout:
                    break
                await asyncio.sleep(0.02)
            # The parent gives connections that are still queued to another worker.
            self.closed = True
            loop.remove_reader(self.inbox)
            if left := set(state.tasks):
                log.error("Worker %d cancels %d unfinished requests", os.getpid(), len(left))
                for task in left:
                    task.cancel(msg="Task cancelled, timeout graceful shutdown exceeded")
                # Cancelled requests still settle their budgets.
                await asyncio.wait(left, timeout=self.options.settle_timeout)
            await self.lifespan.shutdown()

        def can_move(self, protocol):
            return (
                protocol.scheme == "http" and not self.board.words[self.board.stop]
                and any(self.board.usable(i) for i, _ in self.others)
            )

        def pass_on(self, protocol, message):
            """Give an idle connection to another worker when only this one stops."""
            if self.others:
                self.others.append(self.others.pop(0))
            return any(self.board.usable(i) and self.move(protocol, i, message) for i, _ in self.others)

    return WorkerServer


def _run_worker(options, index, board, inbox, outboxes, control) -> int:
    import uvicorn

    os.environ[WORKERS] = str(options.workers)  # The gateway shares the machine's memory between them.
    config = uvicorn.Config(
        options.app, factory=options.factory, host=options.host, port=options.port,
        loop=options.loop, http=options.http, access_log=False, log_level=options.log_level,
        proxy_headers=options.proxy_headers, forwarded_allow_ips=options.forwarded_allow_ips,
        timeout_keep_alive=options.keep_alive,
        ssl_certfile=options.ssl_certfile, ssl_keyfile=options.ssl_keyfile,
    )
    server = _worker_server()(config, options, index, board, inbox, outboxes, control)
    try:
        server.run(sockets=[])
    except Exception as exc:
        if server.started:
            raise
        if options.app != DEFAULT_APP:
            log.exception("Worker %d could not load %s", os.getpid(), options.app)
        else:
            # Same rule as the single-process server: other errors could show a credential.
            from .standalone_config import ConfigurationError

            safe = str(exc) if isinstance(exc, ConfigurationError) else (
                "Check gateway settings, policy and installed extras."
            )
            log.error("Worker %d not started: %s", os.getpid(), safe)
    return 0 if server.started else 3


# Parent process


class Worker:
    """One worker slot. The channel stays open when the process is replaced."""

    def __init__(self, index: int):
        self.index = index
        self.inbox, self.outbox = _channel()
        self.pid = 0
        self.control: socket.socket | None = None
        self.started = self.restart_at = self.quiet = 0.0
        self.kill_at: float | None = None
        self.beat = -1
        self.failures = 0
        self.failed_start = False


class Supervisor:
    def __init__(self, options: Options):
        self.options = options
        self.board = Board(options.workers)
        self.selector = selectors.DefaultSelector()
        self.workers = [Worker(i) for i in range(options.workers)]
        self.sender = Sender(self.board, options.workers, [w.outbox for w in self.workers])
        self.listener = self._bind()
        self.held: deque[tuple[bytes, socket.socket]] = deque()
        self.listening = self.accepting = self.stopping = False
        self.accept_at = self.last_tick = self.last_warning = 0.0
        self.turn = 0
        self.code = 0

    def _bind(self) -> socket.socket:
        host = self.options.host
        listener = socket.socket(socket.AF_INET6 if ":" in host else socket.AF_INET)
        try:
            listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            # Accepted sockets inherit this option.
            listener.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            listener.bind((host, self.options.port))
        except OSError:
            listener.close()
            raise
        listener.setblocking(False)
        return listener

    # Processes

    def spawn(self, worker: Worker) -> None:
        now = time.monotonic()
        line = worker.index * LINE
        for field in (STATE, DEPTH, CONNS, BUSY, FULL):
            self.board.words[line + field] = 0
        self.board.words[self.board.stalled + worker.index] = 0
        worker.started, worker.quiet, worker.kill_at, worker.beat = now, 0.0, None, -1
        signals = {signal.SIGTERM, signal.SIGINT}
        ends = ()
        signal.pthread_sigmask(signal.SIG_BLOCK, signals)
        try:
            ends = ours, theirs = socket.socketpair()
            if (pid := os.fork()) == 0:
                self._child(worker, ours, theirs)
        except OSError as exc:
            for end in ends:
                end.close()
            log.error("Could not start a worker: %s", exc.strerror)
            worker.failed_start = True
            self._schedule_restart(worker)
            return
        finally:
            signal.pthread_sigmask(signal.SIG_UNBLOCK, signals)
        theirs.close()
        ours.setblocking(False)
        worker.pid, worker.control = pid, ours
        self.selector.register(ours, selectors.EVENT_READ, worker)

    def _child(self, worker: Worker, ours: socket.socket, theirs: socket.socket) -> None:
        code = 1
        try:
            signal.set_wakeup_fd(-1)
            signal.signal(signal.SIGTERM, signal.SIG_DFL)
            signal.signal(signal.SIGINT, signal.SIG_IGN)
            signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGTERM, signal.SIGINT})
            self.selector.close()
            for end in (ours, self.listener, *self.wakeup, *(w.control for w in self.workers)):
                if end is not None:
                    end.close()
            for _, sock in self.held:
                sock.close()
            for _, _, fd in self.sender.kept:
                os.close(fd)
            for other in self.workers:
                if other is not worker:
                    other.inbox.close()
            theirs.setblocking(False)
            # The copy of the parent's table is small, and no thread is running yet.
            reserve_descriptors()
            code = _run_worker(
                self.options, worker.index, self.board, worker.inbox, [w.outbox for w in self.workers], theirs,
            )
        except SystemExit as exc:
            code = exc.code if isinstance(exc.code, int) else 1
        except BaseException:
            log.exception("Worker %d failed", os.getpid())
        finally:
            with contextlib.suppress(Exception):
                sys.stdout.flush()
                sys.stderr.flush()
            os._exit(code)

    def reap(self, now: float) -> None:
        for worker in self.workers:
            if not worker.pid:
                continue
            pid, status = os.waitpid(worker.pid, os.WNOHANG)
            if not pid:
                continue
            code = os.waitstatus_to_exitcode(status)
            ready = self.board.words[worker.index * LINE + STATE] != STARTING
            self.board.words[worker.index * LINE + STATE] = STARTING
            self._drop_control(worker)
            worker.pid = 0
            if self.stopping:
                if code and ready:
                    log.error("Worker %d ended with %s", pid, _reason(code))
                    self.code = 1
                continue
            if ready and now - worker.started > 10:
                worker.failures = 0
            worker.failed_start |= not ready
            self._schedule_restart(worker, first_free=ready and worker.failures == 0)
            log.log(
                logging.WARNING if code else logging.INFO, "Worker %d ended with %s%s. Restart in %.1f s",
                pid, _reason(code), "" if ready else " before it was ready", max(0.0, worker.restart_at - now),
            )

    def _schedule_restart(self, worker: Worker, first_free: bool = False) -> None:
        delay = 0.0 if first_free else min(MAX_BACKOFF, 0.5 * 2 ** min(max(worker.failures - 1, 0), 8))
        worker.failures += 1
        worker.restart_at = time.monotonic() + delay

    def _drop_control(self, worker: Worker) -> None:
        if worker.control is not None:
            self.selector.unregister(worker.control)
            worker.control.close()
            worker.control = None

    # Connections

    def usable(self, worker: Worker) -> bool:
        return worker.pid != 0 and self.board.usable(worker.index)

    def place(self, message: bytes, sock: socket.socket) -> bool:
        """Queue a connection for the least loaded worker that has room."""
        words, count = self.board.words, len(self.workers)
        self.turn += 1
        order = [self.workers[(self.turn + i) % count] for i in range(count)]
        order = [w for w in order if self.usable(w)]
        if len(order) > 1:
            busy = [words[w.index * LINE + BUSY] for w in order]
            held = [words[w.index * LINE + CONNS] + self.board.queued(w.index) for w in order]
            # Weigh recent CPU use and open connections against their averages.
            by_busy = 1 / (sum(busy) / len(busy) + 50)
            # A worker killed between a send and its count can leave a sum below zero.
            by_held = 1 / (max(0, sum(held)) / len(held) + 1)
            score = {w: b * by_busy + h * by_held for w, b, h in zip(order, busy, held)}
            order.sort(key=score.__getitem__)
        for worker in order:
            if self.sender.send(worker.index, message, sock.fileno()):
                sock.close()
                return True
        return False

    def accept(self, now: float, most: int = 64) -> None:
        for _ in range(most):
            try:
                # macOS drops a connection that it cannot give a descriptor.
                if not _has_spare_fd(self.listener):
                    raise OSError(errno.EMFILE, os.strerror(errno.EMFILE))
                sock, _ = self.listener.accept()
            except (BlockingIOError, InterruptedError):
                return
            except OSError as exc:
                if exc.errno in (errno.ECONNABORTED, errno.EPROTO):
                    continue
                # Out of descriptors or memory. The kernel keeps the connection queued.
                self.pause_accept(now + 0.1)
                self.warn(now, "Accepting paused: %s", exc.strerror)
                return
            if not self.place(NEW, sock):
                self.held.append((NEW, sock))
                self.pause_accept(now)
                return

    def pause_accept(self, until: float) -> None:
        self.accept_at = until
        if self.accepting:
            self.selector.unregister(self.listener)
            self.accepting = False

    def warn(self, now: float, text: str, *args) -> None:
        if now - self.last_warning > 5 or not self.last_warning:
            self.last_warning = now
            log.warning(text, *args)

    def flush_held(self) -> None:
        while self.held:
            message, sock = self.held[0]
            if not self.place(message, sock):
                return
            self.held.popleft()

    def take_back(self, worker: Worker) -> None:
        """Move connections queued for a stopped or stalled worker to the others."""
        while not self.held and _has_spare_fd(worker.inbox):
            if (item := _receive(worker.inbox)) is None:
                if not worker.pid:
                    # A worker can die between taking a message and counting it.
                    self.board.words[worker.index * LINE + TAKEN] += self.board.queued(worker.index)
                return
            self.board.words[worker.index * LINE + TAKEN] += 1
            message, sock = item
            if sock is not None and not self.place(message, sock):
                self.held.append((message, sock))

    # Main loop

    def on_signal(self) -> None:
        with contextlib.suppress(BlockingIOError):
            for _ in self.wakeup[0].recv(64):
                self.stop()

    def stop(self) -> None:
        if self.stopping:
            log.warning("Second stop signal. Requests in progress are cancelled")
            self.board.words[self.board.stop] = 2
        else:
            log.info("Stopping. Requests in progress have %g seconds", self.options.graceful_timeout)
            self.stopping = True
            if self.listening:
                # Closing the port resets every connection that still waits in the kernel.
                self.accept(time.monotonic(), self.options.backlog + 64)
            self.pause_accept(float("inf"))
            self.listener.close()
            self.board.words[self.board.stop] = 1
        for worker in self.workers:
            if worker.pid:
                worker.kill_at = worker.kill_at or time.monotonic() + self.options.kill_after
                with contextlib.suppress(ProcessLookupError):
                    os.kill(worker.pid, signal.SIGTERM)

    def tick(self, now: float) -> None:
        elapsed, self.last_tick = min(now - self.last_tick, 2 * TICK), now
        words = self.board.words
        self.reap(now)
        for worker in self.workers:
            line = worker.index * LINE
            if not worker.pid:
                if not self.stopping and now >= worker.restart_at:
                    self.spawn(worker)
                continue
            state = words[line + STATE]
            if state == DRAINING and worker.kill_at is None:
                worker.kill_at = now + self.options.kill_after
            # Count only time this process also ran, so a suspended host stalls nobody.
            worker.quiet = 0.0 if state != READY or words[line + BEAT] != worker.beat else worker.quiet + elapsed
            worker.beat = words[line + BEAT]
            words[self.board.stalled + worker.index] = worker.quiet >= STALLED_AFTER
            stuck = 0 < self.options.stuck_timeout < worker.quiet
            if state == STARTING and self.options.stuck_timeout > 0 and worker.kill_at is None:
                stuck = now - worker.started > max(START_LIMIT, self.options.stuck_timeout)
            if stuck or worker.kill_at is not None and now >= worker.kill_at:
                log.error("Worker %d %s. Killing it", worker.pid, "is stuck" if stuck else "did not stop in time")
                os.kill(worker.pid, signal.SIGKILL)
                worker.quiet, worker.kill_at = STALLED_AFTER, now + 5
        self.sender.release()
        self.flush_held()
        for worker in self.workers:
            if not self.usable(worker) and any(map(self.usable, self.workers)):
                self.take_back(worker)
        if (
            not self.accepting and not self.stopping and not self.held and now >= self.accept_at
            and any(map(self.usable, self.workers))
        ):
            if not self.listening:
                try:
                    self.listener.listen(self.options.backlog)
                except OSError as exc:
                    # Linux reports a port that another launcher took meanwhile only now.
                    log.error("Could not listen on port %d: %s", self.options.port, exc.strerror)
                    self.code = 1
                    return self.stop()
                self.listening = True
                log.info("Serving on %s port %d", *self.listener.getsockname()[:2])
            self.selector.register(self.listener, selectors.EVENT_READ, "accept")
            self.accepting = True

    def run(self) -> int:
        self.wakeup = socket.socketpair()
        for end in self.wakeup:
            end.setblocking(False)
        self.selector.register(self.wakeup[0], selectors.EVENT_READ, "signal")
        signal.set_wakeup_fd(self.wakeup[1].fileno())
        # An inherited "ignore" would hide how workers end.
        signal.signal(signal.SIGCHLD, signal.SIG_DFL)
        for number in (signal.SIGTERM, signal.SIGINT):
            signal.signal(number, lambda *_: None)
        self.tick(time.monotonic())
        while True:
            hurry = self.held and any(map(self.usable, self.workers))
            events = self.selector.select(0.005 if hurry else TICK)
            now, changed = time.monotonic(), bool(hurry)
            for key, _ in events:
                if key.data == "accept":
                    if self.accepting:
                        self.accept(now)
                elif key.data == "signal":
                    self.on_signal()
                else:
                    changed = True
                    try:
                        gone = not key.data.control.recv(16)
                    except OSError:
                        gone = True
                    if gone:
                        self._drop_control(key.data)
            if changed or now - self.last_tick >= TICK:
                self.tick(now)
            if self.stopping:
                if not any(w.pid for w in self.workers):
                    return self.finish()
            elif not self.listening and all(w.failed_start for w in self.workers):
                log.error("No worker could start. The gateway is not running. See the worker errors above")
                self.code = 1
                self.stop()

    def finish(self) -> int:
        """Answer connections that no worker is left to take."""
        for worker in self.workers:
            while (item := _receive(worker.inbox)) is not None:
                self.held.append(item)
        for message, sock in self.held:
            if sock is not None:
                with contextlib.suppress(OSError):
                    if message[:1] == REQUEST:
                        sock.send(_BUSY_REPLY)
                sock.close()
        log.info("Stopped")
        return self.code


def _reason(code: int) -> str:
    if code >= 0:
        return f"exit code {code}"
    try:
        return f"signal {signal.Signals(-code).name}"
    except ValueError:
        return f"signal {-code}"  # Most real-time signals have no name.


def serve(options: Options) -> int:
    """Run until a stop signal. Return the process exit code."""
    import resource

    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if soft != hard:
        # macOS refuses values above a kernel limit. The old limit then stays.
        with contextlib.suppress(OSError, ValueError):
            resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    if os.environ.get("FORGEBENCH_GATEWAY_METRICS_TOKEN") and options.workers > 1:
        log.warning("GET /metrics reports only the worker that answers, not the whole gateway")
    try:
        supervisor = Supervisor(options)
    except OSError as exc:
        log.error("Could not listen on %s port %d: %s", options.host, options.port, exc.strerror)
        return 1
    return supervisor.run()


def main() -> None:
    parser = argparse.ArgumentParser(prog="python -m forgebench_gateway.workers", description=__doc__.split("\n")[0])
    add = parser.add_argument
    add("--app", default=DEFAULT_APP, help="application factory as module:name (default: the standalone gateway)")
    add("--workers", type=int, default=4, help="worker processes, usually one per CPU (default: 4)")
    add("--host", default="127.0.0.1")
    add("--port", type=int, default=8000)
    add("--backlog", type=int, default=2048)
    add("--loop", choices=("auto", "asyncio", "uvloop"), default="auto")
    add("--http", choices=("auto", "h11", "httptools"), default="auto")
    add("--keep-alive", type=float, default=5, help="seconds an idle connection stays open (default: 5)")
    add("--graceful-timeout", type=float, default=20, help="seconds for open requests after SIGTERM (default: 20)")
    add("--settle-timeout", type=float, default=5, help="seconds for cancelled requests to settle (default: 5)")
    add("--stuck-timeout", type=float, default=60, help="kill a worker blocked this long. 0 disables (default: 60)")
    add("--no-proxy-headers", dest="proxy_headers", action="store_false")
    add("--forwarded-allow-ips", help="proxies whose client address headers are trusted (default: 127.0.0.1)")
    add("--ssl-certfile")
    add("--ssl-keyfile")
    add("--log-level", choices=("debug", "info", "warning", "error"), default="info")
    args, unknown = parser.parse_known_args()
    if unknown:
        # Do not repeat them. They could include a credential.
        parser.error("unexpected arguments. Use --help for details.")
    if args.workers < 1:
        parser.error("--workers must be at least 1.")
    logging.basicConfig(level=args.log_level.upper(), format="%(levelname)s: %(message)s")
    sys.exit(serve(Options(**vars(args))))


if __name__ == "__main__":
    main()
