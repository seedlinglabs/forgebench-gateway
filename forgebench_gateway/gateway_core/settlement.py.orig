"""Deliver a paid reply even when its settlement has to wait for the ledger.

By the time a call settles, the provider has answered and will charge for it. The
reservation is already durable and covers the call, so losing the answer protects
nothing, and a client that retries pays twice. One rule therefore applies to every
budget store and to buffered and streamed calls:

- The reply waits for its settlement for up to PATIENCE seconds, or until the first
  attempt fails because the store is unavailable.
- Then the reply goes out and the settlement repeats in the background until the
  store accepts it. The whole estimate stays held, so no limit can be passed.
- Before the reply goes out, a warning records the attempt and its exact spend. If
  the process ends first, the hold stays pending and an operator can settle it with
  that amount. Nothing ever releases a hold by itself.
- A store that answers and contradicts the reservation still fails the call. Then
  the hold may not be there to protect the limit.

Repeating is safe because stores ignore an identical settlement.
"""

import asyncio
import logging
import sys
from collections.abc import Awaitable, Callable, Coroutine
from contextlib import asynccontextmanager
from functools import partial
from typing import TypeVar
from weakref import WeakKeyDictionary

from .errors import GatewayError
from .sqlite_writer import unavailable

logger = logging.getLogger(__name__)
T = TypeVar("T")

PATIENCE = 2.0
_RETRY = 0.05, 5.0
_Task = partial(asyncio.Task, eager_start=True) if sys.version_info >= (3, 12) else asyncio.Task


class BudgetUnavailable(GatewayError):
    """The store gave no answer, so repeating the same settlement may still work."""


class _Waiting:
    """The settlements of one event loop, and the apps that will wait for them."""

    def __init__(self):
        self.tasks: set[asyncio.Task] = set()
        self.nudge = asyncio.Event()
        self.apps = 0


_loops: WeakKeyDictionary[asyncio.AbstractEventLoop, _Waiting] = WeakKeyDictionary()


def _waiting() -> _Waiting:
    loop = asyncio.get_running_loop()
    if (waiting := _loops.get(loop)) is None:
        waiting = _loops[loop] = _Waiting()
    return waiting


async def settle(write: Callable[[], Awaitable[object]], attempt: str, actual: int | None) -> bool:
    """Return True once settled, or False if it continues in the background.

    Pass the exact spend, or None if the call stays unresolved and write only
    records evidence. Cancelling the caller does not stop the settlement.
    """
    waiting = _waiting()
    loop = asyncio.get_running_loop()
    ready = loop.create_future()
    late = _Late(ready, attempt, actual)
    task = _Task(_repeat(write, attempt, actual, waiting, ready, late), loop=loop)
    if task.done():
        return ready.result()  # Settled in memory.
    timer = loop.call_later(PATIENCE, late)
    waiting.tasks.add(task)
    task.add_done_callback(waiting.tasks.discard)
    task.add_done_callback(lambda _: timer.cancel())
    return await ready


async def unless_cancelled(operation: Coroutine[None, None, T], undo: Callable[[T], Awaitable[object] | None]) -> T:
    """Take something from a shared store. Give it back if the caller is cancelled before it hears of it."""
    task = _Task(operation, loop=asyncio.get_running_loop())
    try:
        return await asyncio.shield(task)
    except asyncio.CancelledError:

        async def give_back():
            try:
                if (undoing := undo(await task)) is not None:
                    await undoing
            except GatewayError:
                logger.error("A cancelled request may have left something in the store. Reconcile it.")

        returning = _Task(give_back(), loop=asyncio.get_running_loop())
        while not returning.done():
            try:
                await asyncio.wait({returning})
            except asyncio.CancelledError:
                continue
        raise


class _Late:
    """Record the spend, then let the reply go. Once per settlement."""

    def __init__(self, ready: asyncio.Future, attempt: str, actual: int | None):
        self._ready, self._attempt, self._actual = ready, attempt, actual
        self.said = False

    def __call__(self) -> None:
        if self.said:
            return
        self.said = True
        logger.warning(
            "Budget hold %s is still waiting to settle. Known spend: %s",
            self._attempt, "unknown" if self._actual is None else self._actual,
        )
        if not self._ready.done():
            self._ready.set_result(False)


async def _repeat(write, attempt, actual, waiting, ready, late) -> None:
    delay, longest = _RETRY
    try:
        while True:
            try:
                await write()
                break
            except Exception as error:  # noqa: BLE001 - Stores have no shared error type.
                if isinstance(error, (BudgetUnavailable, OSError)) or unavailable(error):
                    late()
                elif actual is None and isinstance(error, GatewayError):
                    late()  # There is no spend to lose. The whole call stays held.
                    return
                elif ready.done():
                    _reconcile(attempt, actual, error)
                    return
                else:
                    ready.set_exception(error)
                    return
            # Shutdown leaves the nudge set, so keep a floor between attempts.
            await asyncio.sleep(_RETRY[0])
            try:
                async with asyncio.timeout(delay):
                    await waiting.nudge.wait()
            except TimeoutError:
                pass
            delay = min(2 * delay, longest)
        if late.said:
            logger.info("Budget hold %s has settled", attempt)
        elif not ready.done():
            ready.set_result(True)
    except asyncio.CancelledError:
        if actual is not None:
            _reconcile(attempt, actual, None)
        ready.cancel()
        raise


def _reconcile(attempt: str, actual: int | None, error: Exception | None) -> None:
    logger.error(
        "Budget hold %s may still be pending (%s). Known spend: %s",
        attempt, "stopped" if error is None else type(error).__name__, "unknown" if actual is None else actual,
    )


@asynccontextmanager
async def app_lifetime(timeout: float = 5.0):
    """Give waiting settlements a last chance before the app closes its stores."""
    waiting = _waiting()
    waiting.apps += 1
    try:
        yield
    finally:
        waiting.apps -= 1
        waiting.nudge.set()
        try:
            if waiting.tasks:
                await asyncio.wait(set(waiting.tasks), timeout=timeout)
            if not waiting.apps:  # Another app on this loop keeps them going.
                left = set(waiting.tasks)
                for task in left:
                    task.cancel()
                if left:
                    await asyncio.gather(*left, return_exceptions=True)
        finally:
            waiting.nudge.clear()
