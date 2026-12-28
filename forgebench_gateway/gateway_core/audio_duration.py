"""Estimate the duration of a transcription upload.

The budget gate reserves before the provider is dialled, so the duration has to
be known (or bounded) from the upload alone. WAV, MP3, FLAC, OGG/Opus and M4A
carry their length in a header that ``tinytag`` reads without decoding. WebM
(what browser ``MediaRecorder`` produces) is measured from its Duration element,
or, when the recorder never wrote one, from the last block's timestamp
(:func:`_webm_seconds`). Anything else tinytag cannot parse
gets an UPPER bound from the byte size at a deliberately low Opus bitrate
(``_FLOOR_BITRATE_BPS``): the lower the assumed bitrate, the longer the implied
duration, so the bound errs toward reserving too much rather than too little.

The caller supplies the cap. A measured duration over it raises
:class:`AudioTooLong` before admission. When the size bound exceeds the cap
(a 2-minute 48 kbps WebM bounds at 960 s), the probe returns the cap if the
clip can plausibly fit within it. A duration reported by the provider can
replace the estimate at settlement.

The header is client-controlled, and it drives the reservation AND the billed
quantity when the provider reports no duration and no authoritative cost is
available (e.g. ``gemini-3.5-transcribe``, ``vertex-*``). So a header that claims
less time than the bytes can hold is not trusted: if ``size * 8 / header_seconds``
exceeds ``_CEILING_BITRATE_BPS`` (1.6 Mbps, above 48 kHz stereo PCM16) the upload
is refused as :class:`AudioInconsistent` before
anything is reserved. Consequence: the reserved / fallback-billed duration is
never below ``size / 200,000`` s. Trade-offs: (a) a legitimate file with
megabytes of embedded cover art or tags in a short clip is refused; strip it
first. (b) A plausible-but-low claim (e.g. a 128 kbps MP3 claiming a tenth of
its length) is still understated by up to that bitrate ratio; closing that needs
decoding, which is rejected below, and the provider's reported duration, which
replaces the probe wherever it exists, is the real defence.

Rejected: decoding with ffmpeg (a native dependency and CPU on the request path
for a number the provider reports anyway); trusting the byte size alone for
formats we can parse (a 40 kbps MP3 and a 1.4 Mbps WAV differ 35x); and
``mutagen`` (GPL-2.0-or-later, which self-hosted and air-gapped builds would
redistribute; tinytag is MIT).
"""

from __future__ import annotations

import io
import math
import struct
from collections.abc import Callable
from decimal import Decimal
from typing import Optional

DEFAULT_MAX_AUDIO_SECONDS = 600

_FLOOR_BITRATE_BPS = 6_000  # conservative Opus floor, bits per second
# Densest honest speech container: 48 kHz stereo PCM16 is 1,536,000 bps; 1.6 Mbps
# leaves room for headers and a little tag data.
_CEILING_BITRATE_BPS = 1_600_000
# Densest plausible LOSSY speech/music stream (MP3 320 kbps). The duration of
# ``size`` bytes of lossy audio is at least ``size * 8 / this``, so it is the
# floor we reserve and bill however low the header or container claims.
_LOSSY_MAX_BITRATE_BPS = 320_000


def _max_bitrate(data: bytes) -> int:
    """Densest plausible bitrate for the container, from its magic bytes."""
    lossless = data[:4] == b"fLaC" or (data[:4] == b"RIFF" and data[8:12] == b"WAVE")
    return _CEILING_BITRATE_BPS if lossless else _LOSSY_MAX_BITRATE_BPS


class AudioInconsistent(Exception):
    """The container header claims a duration the payload cannot possibly fit in."""

    def __init__(self, claimed_seconds: Decimal, size_bytes: int) -> None:
        self.claimed_seconds = claimed_seconds
        self.size_bytes = size_bytes
        super().__init__(
            f"the audio header claims {claimed_seconds} s but the file is {size_bytes} bytes, "
            "more than any speech format holds in that time"
        )


class NotAudio(Exception):
    """The upload does not start with the signature of any accepted audio container."""

    def __init__(self) -> None:
        super().__init__("the upload is not audio in a supported format (wav, mp3, flac, ogg, m4a/mp4, webm, amr)")


def looks_like_audio(data: bytes) -> bool:
    """Cheap magic-byte sniff for the containers the Transcription route accepts.
    Not validation (a forged header still passes, and the duration/size bounds
    and provider are the backstop); it only stops obvious non-audio being
    forwarded and billed."""
    h = data[:12]
    return (
        (h[:4] == b"RIFF" and h[8:12] == b"WAVE")
        or h[:3] == b"ID3"
        or (len(h) >= 2 and h[0] == 0xFF and (h[1] & 0xE0) == 0xE0)  # MPEG / ADTS frame sync
        or h[:4] in (b"fLaC", b"OggS", b"\x1aE\xdf\xa3")
        or h[4:8] == b"ftyp"
        or h[:5] == b"#!AMR"
    )


class AudioTooLong(Exception):
    """The upload's duration (probed or bounded) exceeds the configured maximum."""

    def __init__(self, seconds: Decimal, limit_seconds: int) -> None:
        self.seconds = seconds
        self.limit_seconds = limit_seconds
        super().__init__(f"audio is about {seconds} s; the maximum is {limit_seconds} s")


def _from_header(data: bytes, filename: Optional[str] = None) -> Optional[Decimal]:
    # The filename is only a format hint: a raw MP3 with no ID3 tag (what
    # OpenAI's speech endpoint returns) starts on a bare frame sync that tinytag
    # can't identify from the bytes alone, but parses once told it is ".mp3".
    try:
        from tinytag import TinyTag

        length = TinyTag.get(filename=filename or None, file_obj=io.BytesIO(data), tags=False).duration
    except Exception:
        return None
    if length is None or length <= 0:
        return None
    return Decimal(str(round(float(length), 3)))


# Matroska/WebM element ids. Masters are stepped into rather than skipped, so a
# live recording's unknown-size Segment and Clusters read the same as sized ones.
_EBML_MASTERS = frozenset({0x18538067, 0x1549A966, 0x1F43B675, 0xA0})  # Segment, Info, Cluster, BlockGroup
_TIMECODE_SCALE, _DURATION, _CLUSTER_TIME, _SIMPLE_BLOCK, _BLOCK = 0x2AD7B1, 0x4489, 0xE7, 0xA3, 0xA1
# The walk runs on the request path over client bytes. A real recording has ~50 blocks per second,
# so this covers hours; a file of millions of tiny elements stops here and gets the size bound.
_WEBM_MAX_ELEMENTS = 200_000


def _vint(data: bytes, pos: int, *, keep_marker: bool) -> tuple[Optional[int], int]:
    """An EBML variable-length integer at ``pos``: (value, next pos). Value -1 is an unknown size."""
    if pos >= len(data) or data[pos] == 0:
        return None, pos
    length = 9 - data[pos].bit_length()
    if pos + length > len(data):
        return None, pos
    value = int.from_bytes(data[pos:pos + length], "big")
    if keep_marker:
        return value, pos + length
    value &= (1 << (7 * length)) - 1
    return (-1 if value == (1 << (7 * length)) - 1 else value), pos + length


def _webm_seconds(data: bytes) -> Optional[Decimal]:
    """A WebM's length: its Duration, or the latest block timestamp, whichever is later."""
    if data[:4] != b"\x1aE\xdf\xa3":
        return None
    scale, duration, cluster, last = 1_000_000, 0.0, None, 0
    pos = 0
    for _ in range(_WEBM_MAX_ELEMENTS):
        if pos >= len(data):
            break
        element, pos = _vint(data, pos, keep_marker=True)
        size, pos = _vint(data, pos, keep_marker=False)
        if element is None or size is None:
            break
        if element in _EBML_MASTERS:
            continue
        if size < 0 or pos + size > len(data):
            break
        body = data[pos:pos + size]
        pos += size
        if element == _TIMECODE_SCALE and body:
            scale = int.from_bytes(body, "big")
        elif element == _DURATION and size in (4, 8):
            duration = struct.unpack(">f" if size == 4 else ">d", body)[0]
        elif element == _CLUSTER_TIME and body:
            cluster = int.from_bytes(body, "big")
        elif element in (_SIMPLE_BLOCK, _BLOCK) and cluster is not None:
            _track, at = _vint(body, 0, keep_marker=False)
            if _track is not None and at + 2 <= len(body):
                last = max(last, cluster + int.from_bytes(body[at:at + 2], "big", signed=True))
    else:
        return None
    try:
        ticks = max(duration if math.isfinite(duration) else 0.0, float(last))
        if ticks <= 0 or scale <= 0:
            return None
        return Decimal(str(round(ticks * scale / 1e9, 3)))
    except OverflowError:
        return Decimal("Infinity")


def bound_from_size(size_bytes: int) -> Decimal:
    """Upper bound on the duration of ``size_bytes`` of audio at the floor bitrate."""
    return (Decimal(size_bytes) * 8 / _FLOOR_BITRATE_BPS).quantize(Decimal("0.001"))


def probe_seconds(
    data: bytes,
    filename: Optional[str] = None,
    *,
    limit: int,
    read_header: Callable[[bytes, Optional[str]], Optional[Decimal]] = _from_header,
) -> Decimal:
    """The duration to reserve for ``data``; raises :class:`AudioTooLong` over the cap.

    ``filename`` (the upload's name) lets the probe recognise header-less formats
    by extension; the bytes are still what is measured.
    """
    if not looks_like_audio(data):
        raise NotAudio()
    # The header and the container are client-controlled: never reserve or bill
    # below what the bytes need at the densest plausible bitrate for the format.
    floor = (Decimal(len(data)) * 8 / _max_bitrate(data)).quantize(Decimal("0.001"))
    seconds = read_header(data, filename) or _webm_seconds(data)
    if seconds is None:
        # Un-parseable: longer than the cap even at the densest
        # bitrate is refused; otherwise reserve the size bound, at most the cap.
        if floor > limit:
            raise AudioTooLong(floor, limit)
        return max(floor, min(bound_from_size(len(data)), Decimal(limit)))
    if Decimal(len(data)) * 8 > seconds * _CEILING_BITRATE_BPS:
        raise AudioInconsistent(seconds, len(data))
    seconds = max(seconds, floor)
    if seconds > limit:
        raise AudioTooLong(seconds, limit)
    return seconds
