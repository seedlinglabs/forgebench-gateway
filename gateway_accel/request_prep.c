/* Check, size and rewrite a Chat or Messages request in one pass over its bytes.

   Everything here is strict. A request with a repeated member name, an unknown
   field or anything else that needs a decision is declined, and the gateway
   handles it in Python. The sizes match prompt_sizing.token_sizes, including the
   order of its floating point additions. The passes over text never allocate. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <math.h>
#include <stdint.h>
#include <string.h>
#include "json_codec.h"

enum { SCRATCH_WORDS = 8192, OUT_SLACK = 128 };
/* What a pass reports besides the upstream body. request_engine.py unpacks these in order. */
enum { R_ENTRY, R_USAGE, R_BOUND, R_EXTRA, R_CACHE, R_STREAM, R_WANTS_USAGE, R_TOOLS, R_MAX, R_MAX_COMPLETION, R_N,
       R_SEEN, R_TOOLS_AT, R_TOOLS_END, R_CHECK_TOOLS, REC_WORDS };
/* Below this, giving the GIL away costs more than it helps. */
#define RELEASE_BYTES 32768

#define MAX_DEPTH 64
#define MAX_KEYS 64
#define MAX_RAW (16u << 20)
#define FAIL SIZE_MAX

/* Why a request was declined. Only for tests and counters. */
enum { SYNTAX = 1, STRING, KEY, DUPLICATE, DEPTH, NUMBER, FIELD, MODEL, SPACE, SHAPE };

/* ---- 64-byte masks ---- */
#define BLOCKS 1
#if defined(FORGEBENCH_SCALAR)
#undef BLOCKS
#elif defined(__aarch64__) && defined(__ARM_NEON) && defined(__AARCH64EL__)
#include <arm_neon.h>
typedef uint8x16x4_t block;
static inline block load64(const uint8_t *p)
{
    return (block){{vld1q_u8(p), vld1q_u8(p + 16), vld1q_u8(p + 32), vld1q_u8(p + 48)}};
}
static inline uint64_t bits(uint8x16_t a, uint8x16_t b, uint8x16_t c, uint8x16_t d)
{
    const uint8x16_t w = {1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128};
    uint8x16_t s = vpaddq_u8(vpaddq_u8(vandq_u8(a, w), vandq_u8(b, w)), vpaddq_u8(vandq_u8(c, w), vandq_u8(d, w)));
    return vgetq_lane_u64(vreinterpretq_u64_u8(vpaddq_u8(s, s)), 0);
}
#define EACH(v, f) bits(f((v).val[0]), f((v).val[1]), f((v).val[2]), f((v).val[3]))
static inline uint8x16_t is_quote(uint8x16_t v) { return vceqq_u8(v, vdupq_n_u8('"')); }
static inline uint8x16_t is_slash(uint8x16_t v) { return vceqq_u8(v, vdupq_n_u8('\\')); }
/* Controls, DEL and every byte of a multibyte character. */
static inline uint8x16_t is_rare(uint8x16_t v)
{
    return vorrq_u8(vcltq_s8(vreinterpretq_s8_u8(v), vdupq_n_s8(0x20)), vceqq_u8(v, vdupq_n_u8(0x7f)));
}
#elif defined(__SSE2__)
#include <emmintrin.h>
typedef struct { __m128i val[4]; } block;
static inline block load64(const uint8_t *p)
{
    block b;
    for (int i = 0; i < 4; i++) b.val[i] = _mm_loadu_si128((const __m128i *)(p + 16 * i));
    return b;
}
#define BITS(x) ((uint64_t)(unsigned)_mm_movemask_epi8(x))
#define EACH(v, f) (BITS(f((v).val[0])) | BITS(f((v).val[1])) << 16 | BITS(f((v).val[2])) << 32 | BITS(f((v).val[3])) << 48)
static inline __m128i is_quote(__m128i v) { return _mm_cmpeq_epi8(v, _mm_set1_epi8('"')); }
static inline __m128i is_slash(__m128i v) { return _mm_cmpeq_epi8(v, _mm_set1_epi8('\\')); }
static inline __m128i is_rare(__m128i v)
{
    return _mm_or_si128(_mm_cmplt_epi8(v, _mm_set1_epi8(0x20)), _mm_cmpeq_epi8(v, _mm_set1_epi8(0x7f)));
}
#else
#undef BLOCKS /* one byte at a time */
#endif

/* ---- text measures ---- */

/* Sums over strings. Subtract the corrections from RAW to get the decoded characters, the decoded
   UTF-8 bytes, or the characters json.dumps(ensure_ascii=False) writes. */
typedef struct { uint64_t raw, chars, bytes, rend, del, supp, cls[9], wide; } acc;

static inline int class_of(uint32_t c)
{
    if (c < 0x0250) return 0;
    if (c >= 0x3000 && c <= 0x9FFF) {
        if (c >= 0x4E00 || c <= 0x30FF || (c >= 0x3400 && c <= 0x4DBF)) return 1;
        return c >= 0x3130 && c <= 0x318F ? 2 : 8;
    }
    if (c >= 0xAC00 && c <= 0xD7AF) return 2;
    if (c >= 0x0400 && c <= 0x052F) return 3;
    if (c < 0x1000) {
        if ((c >= 0x0600 && c <= 0x06FF) || (c >= 0x0750 && c <= 0x077F)) return 4;
        if (c >= 0x0900 && c <= 0x097F) return 5;
        return c >= 0x0E00 && c <= 0x0E7F ? 6 : 8;
    }
    if (c >= 0x1100 && c <= 0x11FF) return 2;
    if (c >= 0x1E00 && c <= 0x1EFF) return 0;
    if (c == 0x200D || (c >= 0x2600 && c <= 0x27BF) || (c >= 0x2B00 && c <= 0x2BFF) || c == 0xFE0F) return 7;
    if (c >= 0x1F000 && c <= 0x1FAFF) return 7;
    if ((c >= 0xFB50 && c <= 0xFDFF) || (c >= 0xFE70 && c <= 0xFEFF)) return 4;
    if ((c >= 0xFF00 && c <= 0xFFEF) || (c >= 0x20000 && c <= 0x2FFFF)) return 1;
    return 8;
}

typedef struct { uint32_t lo, hi; int cls; } range;
/* The common classes with two or three bytes per character. */
static const range RUNS[] = {{0x4E00, 0x9FFF, 1}, {0x3000, 0x30FF, 1}, {0x0400, 0x052F, 3}, {0x0080, 0x024F, 0}, {0xAC00, 0xD7AF, 2},
                             {0x0600, 0x06FF, 4}, {0x0900, 0x097F, 5}, {0x0E00, 0x0E7F, 6}};

static inline void wide(acc *a, uint32_t c) { a->cls[class_of(c)]++; a->wide++; a->supp += c >= 0x10000; }

/* The order and grouping of prompt_sizing's _tokens_from_counts, so that both round alike. */
static uint64_t tokens(const acc *a, uint64_t length)
{
    if (a->wide == 0) return (2 * length + 8) / 9;
    static const double rate[8] = {0.818, 0.782, 0.274, 0.370, 0.358, 0.429, 1.781, 0.818};
    double total = (double)(length - a->wide) / 4.5;
    total += (double)a->cls[0] / 4.5;
    for (int i = 0; i < 8; i++) {
        /* Round the product first, as Python does. A compiler may otherwise fuse the two steps. */
        volatile double term = (double)a->cls[i + 1] * rate[i];
        total += term;
    }
    const uint64_t n = (uint64_t)ceil(total);
    return n ? n : 1;
}

static void add(acc *a, const acc *b)
{
    a->raw += b->raw; a->chars += b->chars; a->bytes += b->bytes;
    if (b->wide) for (int i = 0; i < 9; i++) a->cls[i] += b->cls[i];
    a->wide += b->wide;
}

/* ---- the reader ---- */

typedef struct {
    const uint8_t *d, *table;
    size_t n, table_len, out_len, at, copied, used, keys, keys_len;
    uint8_t *out;
    uint64_t *rec, *scratch;
    int depth, error, cache;
} reader;

static size_t fail(reader *r, int why) { if (!r->error) r->error = why; return FAIL; }

static inline size_t space(const reader *r, size_t i)
{
    while (i < r->n && (r->d[i] == ' ' || r->d[i] == '\n' || r->d[i] == '\r' || r->d[i] == '\t')) i++;
    return i;
}

static int hex4(const reader *r, size_t i, uint32_t *out)
{
    if (r->n - i < 4) return 0;
    uint32_t v = 0;
    for (int k = 0; k < 4; k++) {
        uint32_t c = r->d[i + k];
        if (c - '0' <= 9) c -= '0';
        else if ((c | 32) - 'a' <= 5) c = (c | 32) - 'a' + 10;
        else return 0;
        v = v << 4 | c;
    }
    *out = v;
    return 1;
}

/* 1: decodes to one character that json.dumps escapes again. 2: a slash. 3: \u. */
static const uint8_t ESCAPE[256] = {['"'] = 1, ['\\'] = 1, ['b'] = 1, ['f'] = 1, ['n'] = 1, ['r'] = 1, ['t'] = 1, ['/'] = 2, ['u'] = 3};

/* One character or escape at I that the mask loop leaves out. */
static size_t rare(reader *r, size_t i, acc *a)
{
    const uint8_t *d = r->d;
    const uint32_t c = d[i];
    const size_t left = r->n - i;
    if (c == '\\') {
        if (left < 2) return fail(r, STRING);
        const int kind = ESCAPE[d[i + 1]];
        if (kind == 1 || kind == 2) {
            a->chars++; a->bytes++; a->rend += kind == 2;
            return i + 2;
        }
        uint32_t u, low;
        if (kind != 3 || !hex4(r, i + 2, &u)) return fail(r, STRING);
        size_t size = 6;
        if (u >= 0xD800 && u <= 0xDFFF) {
            if (u >= 0xDC00 || left < 12 || d[i + 6] != '\\' || d[i + 7] != 'u' || !hex4(r, i + 8, &low)
                || low < 0xDC00 || low > 0xDFFF) return fail(r, STRING);
            u = 0x10000 + ((u - 0xD800) << 10) + (low - 0xDC00);
            size = 12;
        }
        a->chars += size - 1;
        a->bytes += size - (1 + (u >= 0x80) + (u >= 0x800) + (u >= 0x10000));
        if (u >= 0x80) { wide(a, u); a->rend += size - 1; }
        else if (u < 0x20) a->rend += size - (u == 8 || u == 9 || u == 10 || u == 12 || u == 13 ? 2 : 6);
        else { a->rend += size - 1 - (u == '"' || u == '\\'); a->del += u == 0x7f; }
        return i + size;
    }
    if (c < 0x20) return fail(r, STRING);
    if (c < 0x80) { a->del += c == 0x7f; return i + 1; }
    uint32_t u;
    size_t size;
    #define CONT(k) ((d[i + k] & 0xC0) == 0x80)
    if (c >= 0xC2 && c < 0xE0 && left >= 2 && CONT(1)) { u = (c & 31) << 6 | (d[i + 1] & 63); size = 2; }
    else if (c >= 0xE0 && c < 0xF0 && left >= 3 && CONT(1) && CONT(2)) {
        u = (c & 15) << 12 | (uint32_t)(d[i + 1] & 63) << 6 | (d[i + 2] & 63); size = 3;
        if (u < 0x800 || (u >= 0xD800 && u <= 0xDFFF)) return fail(r, STRING);
    } else if (c >= 0xF0 && c < 0xF5 && left >= 4 && CONT(1) && CONT(2) && CONT(3)) {
        u = (c & 7) << 18 | (uint32_t)(d[i + 1] & 63) << 12 | (uint32_t)(d[i + 2] & 63) << 6 | (d[i + 3] & 63); size = 4;
        if (u < 0x10000 || u > 0x10FFFF) return fail(r, STRING);
    } else return fail(r, STRING);
    /* Text stays in one script for whole words. Count those without touching memory. */
    for (size_t k = 0; size < 4 && k < sizeof RUNS / sizeof *RUNS; k++) {
        const uint32_t lo = RUNS[k].lo, hi = RUNS[k].hi;
        if (u < lo || u > hi) continue;
        size_t j = i + size, count = 1;
        if (size == 2) {
            for (; r->n - j >= 2 && (d[j] & 0xE0) == 0xC0 && (d[j + 1] & 0xC0) == 0x80; j += 2, count++) {
                u = (uint32_t)(d[j] & 31) << 6 | (d[j + 1] & 63);
                if (u < lo || u > hi) break;
            }
        } else {
            for (; r->n - j >= 3 && (d[j] & 0xF0) == 0xE0 && (d[j + 1] & 0xC0) == 0x80 && (d[j + 2] & 0xC0) == 0x80; j += 3, count++) {
                u = (uint32_t)(d[j] & 15) << 12 | (uint32_t)(d[j + 1] & 63) << 6 | (d[j + 2] & 63);
                if (u < lo || u > hi) break;
            }
        }
        a->cls[RUNS[k].cls] += count; a->wide += count;
        a->chars += count * (size - 1); a->rend += count * (size - 1);
        return j;
    }
    wide(a, u);
    a->chars += size - 1; a->rend += size - 1;
    return i + size;
}

/* Measure a string. I follows its opening quote, the result its closing one. */
static size_t string(reader *r, size_t i, acc *a)
{
    const uint8_t *d = r->d;
    const size_t start = i, n = r->n;
    for (;;) {
        size_t stop = n;
#ifdef BLOCKS
        if (n - i >= 64) {
            stop = i + 64;
            const block v = load64(d + i);
            const uint64_t slash = EACH(v, is_slash), quote = EACH(v, is_quote);
            uint64_t escaped = 0;
            if (slash) {
                const uint64_t odd = 0xAAAAAAAAAAAAAAAAull;
                const uint64_t ends = ((slash << 1 | odd) - slash) ^ odd;
                escaped = ends ^ slash;
                if ((ends & slash) >> 63) stop--; /* the next block starts with this backslash */
            }
            const uint64_t end = quote & ~escaped;
            const uint64_t inside = end ? (end & -end) - 1 : ~0ull;
            if (!((EACH(v, is_rare) & ~escaped) & inside)) {
                uint64_t left = escaped & inside, count = 0, slashes = 0;
                while (left) {
                    const int kind = ESCAPE[d[i + (size_t)__builtin_ctzll(left)]];
                    if (kind == 0 || kind == 3) break;
                    count++; slashes += kind == 2;
                    left &= left - 1;
                }
                if (!left) {
                    a->chars += count; a->bytes += count; a->rend += slashes;
                    if (end) {
                        i += (size_t)__builtin_ctzll(end);
                        a->raw += i - start;
                        return i + 1;
                    }
                    i = stop;
                    continue;
                }
            }
        }
#endif
        while (i < stop) {
            const uint8_t c = d[i];
            if (c == '"') { a->raw += i - start; return i + 1; }
            if (c == '\\' || c < 0x20 || c >= 0x7f) { if ((i = rare(r, i, a)) == FAIL) return FAIL; }
            else i++;
        }
        if (i >= n) return fail(r, STRING);
    }
}

static inline uint64_t load8(const uint8_t *p) { uint64_t v; memcpy(&v, p, 8); return v; }

/* The end of a plain member name or word. Escapes and other scripts are left to the parser. */
static size_t word(reader *r, size_t i)
{
    for (; i < r->n; i++) {
        const uint8_t c = r->d[i];
        if (c == '"') return i;
        if (c < 0x20 || c >= 0x7f || c == '\\') break;
    }
    return fail(r, KEY);
}

static uint64_t hash(const uint8_t *p, size_t n)
{
    uint64_t a = 0, b = 0;
    if (n >= 8) { a = load8(p); b = load8(p + n - 8); }
    else for (size_t i = 0; i < n; i++) a = a << 8 | p[i];
    a = (a ^ n) * 0x9E3779B97F4A7C15ull;
    a = (a ^ a >> 32 ^ b) * 0xD6E8FEB86659FD93ull;
    return a ^ a >> 32;
}

/* The members of an open object. */
typedef struct { size_t base, key, end, before; uint64_t seen; int first; } members;

static int open_(reader *r) { return ++r->depth > MAX_DEPTH ? (fail(r, DEPTH), 0) : 1; }

/* I follows '{' or a value. Returns 1 at a member's value (r->at), 0 after '}', -1 to decline. */
static int next(reader *r, members *m, size_t i)
{
    const uint8_t *d = r->d;
    i = space(r, i);
    if (i >= r->n) { fail(r, SYNTAX); return -1; }
    m->before = i;
    if (d[i] == '}' ) { r->keys = m->base; r->depth--; r->at = i + 1; return 0; }
    if (!m->first) {
        if (d[i] != ',') { fail(r, SYNTAX); return -1; }
        i = space(r, i + 1);
    }
    m->first = 0;
    if (i >= r->n || d[i] != '"') { fail(r, SYNTAX); return -1; }
    m->key = i + 1;
    const size_t end = word(r, i + 1);
    if (end == FAIL) return -1;
    m->end = end;
    const size_t size = end - m->key, count = r->keys - m->base;
    if (count >= MAX_KEYS || r->keys >= r->keys_len) { fail(r, KEY); return -1; }
    const uint64_t h = hash(d + m->key, size), bit = 1ull << (h >> 58);
    if (m->seen & bit)
        for (size_t k = m->base; k < r->keys; k++)
            if (r->scratch[2 * k] == h) {
                const uint64_t other = r->scratch[2 * k + 1];
                if ((other & 0xFFFFFFFF) == size && !memcmp(d + (other >> 32), d + m->key, size)) { fail(r, DUPLICATE); return -1; }
            }
    m->seen |= bit;
    r->scratch[2 * r->keys] = h;
    r->scratch[2 * r->keys + 1] = (uint64_t)m->key << 32 | size;
    r->keys++;
    i = space(r, end + 1);
    if (i >= r->n || d[i] != ':') { fail(r, SYNTAX); return -1; }
    i = space(r, i + 1);
    if (i >= r->n) { fail(r, SYNTAX); return -1; }
    r->at = i;
    return 1;
}
static inline members begin(reader *r) { return (members){.base = r->keys, .first = 1}; }

static inline int named(const reader *r, const members *m, const char *name, size_t size)
{
    return m->end - m->key == size && !memcmp(r->d + m->key, name, size);
}
#define IS(name) named(r, &m, name, sizeof(name) - 1)
#define WORD(i, end, name) ((end) - (i) == sizeof(name) - 1 && !memcmp(r->d + (i), name, sizeof(name) - 1))

static inline int is_digit(const reader *r, size_t i) { return i < r->n && (unsigned)(r->d[i] - '0') <= 9; }

/* RENDERED numbers must already have json.dumps's form. */
static size_t number(reader *r, size_t i, int rendered)
{
    const uint8_t *d = r->d;
    const size_t start = i;
    if (i < r->n && d[i] == '-') i++;
    if (!is_digit(r, i)) return fail(r, SYNTAX);
    const size_t whole = i;
    while (is_digit(r, i)) i++;
    const size_t digits = i - whole;
    const int zero = d[whole] == '0';
    if (zero && digits > 1) return fail(r, SYNTAX);
    if (digits > 15) return fail(r, NUMBER);
    if (i >= r->n || (d[i] != '.' && (d[i] | 32) != 'e')) return zero && whole > start ? fail(r, NUMBER) : i;
    if (d[i] == '.') {
        const size_t from = ++i;
        while (is_digit(r, i)) i++;
        const size_t places = i - from;
        if (places == 0) return fail(r, SYNTAX);
        if (places > 32) return fail(r, NUMBER);
        if (rendered) {
            if (digits + places > 15 || (places > 1 && d[i - 1] == '0')) return fail(r, NUMBER);
            if (zero && places >= 4 && d[from] == '0' && d[from + 1] == '0' && d[from + 2] == '0' && d[from + 3] == '0')
                return fail(r, NUMBER);
        }
    }
    if (i < r->n && (d[i] | 32) == 'e') {
        if (rendered) return fail(r, NUMBER);
        i++;
        if (i < r->n && (d[i] == '+' || d[i] == '-')) i++;
        const size_t from = i;
        while (is_digit(r, i)) i++;
        if (i == from) return fail(r, SYNTAX);
        if (i - from > 2) return fail(r, NUMBER);
    }
    return i;
}

static size_t literal(reader *r, size_t i, const char *text, size_t size)
{
    return r->n - i >= size && !memcmp(r->d + i, text, size) ? i + size : fail(r, SYNTAX);
}

/* TOOL, FUNCTION and PARAMETERS find Chat's top-level schema, where some keywords are refused. */
enum { ANY, CHAT_TOOL, CHAT_FUNCTION, CHAT_PARAMETERS, CLAUDE_TOOL };
enum { IN_CHAT_TOOLS = 1 };

/* Check any value. With A, also measure how json.dumps writes it. */
static size_t value(reader *r, size_t i, acc *a, int kind, int flags)
{
    const uint8_t *d = r->d;
    if (i >= r->n) return fail(r, SYNTAX);
    acc unused;
    switch (d[i]) {
    case '"':
        if (kind) return fail(r, SHAPE);
        if (a) { a->raw += 2; return string(r, i + 1, a); }
        return string(r, i + 1, &unused);
    case '{': {
        if (!open_(r)) return FAIL;
        members m = begin(r);
        int step;
        i++;
        while ((step = next(r, &m, i)) > 0) {
            const size_t at = r->at;
            if (a) a->raw += m.end - m.key + 4 + (r->keys - m.base > 1 ? 2 : 0);
            int child = ANY;
            if (IS("cache_control")) r->cache = 1;
            else if (kind == CHAT_TOOL && IS("function")) child = d[at] == '{' ? CHAT_FUNCTION : ANY;
            else if (kind == CHAT_FUNCTION && IS("parameters")) child = d[at] == '{' ? CHAT_PARAMETERS : ANY;
            else if (kind == CLAUDE_TOOL && IS("type")) {
                if (d[at] != '"' || !(r->n - at > 8 && !memcmp(d + at, "\"custom\"", 8))) return fail(r, SHAPE);
            } else if (flags & IN_CHAT_TOOLS) {
                if ((IS("pattern") && d[at] == '"') || IS("patternProperties")) r->rec[R_CHECK_TOOLS] = 1;
                if (kind == CHAT_PARAMETERS && (IS("oneOf") || IS("anyOf") || IS("allOf") || IS("enum") || IS("const") || IS("not")))
                    return fail(r, SHAPE);
            }
            if ((i = value(r, at, a, child, flags)) == FAIL) return FAIL;
        }
        if (step < 0) return FAIL;
        if (a) a->raw += 2;
        return r->at;
    }
    case '[': {
        if (kind || !open_(r)) return fail(r, SHAPE);
        if (a) a->raw += 2;
        i = space(r, i + 1);
        if (i < r->n && d[i] == ']') { r->depth--; return i + 1; }
        for (;;) {
            if ((i = value(r, i, a, ANY, flags)) == FAIL) return FAIL;
            i = space(r, i);
            if (i >= r->n) return fail(r, SYNTAX);
            if (d[i] == ']') { r->depth--; return i + 1; }
            if (d[i] != ',') return fail(r, SYNTAX);
            if (a) a->raw += 2;
            i = space(r, i + 1);
        }
    }
    default: break;
    }
    if (kind) return fail(r, SHAPE);
    size_t end;
    switch (d[i]) {
    case 't': end = literal(r, i, "true", 4); break;
    case 'f': end = literal(r, i, "false", 5); break;
    case 'n': end = literal(r, i, "null", 4); break;
    default: end = number(r, i, a != NULL);
    }
    if (a && end != FAIL) a->raw += end - i;
    return end;
}

/* ---- the output ---- */

static int put(reader *r, const uint8_t *p, size_t size)
{
    if (r->out_len - r->used < size) { fail(r, SPACE); return 0; }
    memcpy(r->out + r->used, p, size);
    r->used += size;
    return 1;
}

/* Copy the input up to FROM, write TEXT and continue at TO. */
static int edit(reader *r, size_t from, size_t to, const void *text, size_t size)
{
    if (!put(r, r->d + r->copied, from - r->copied) || !put(r, text, size)) return 0;
    r->copied = to;
    return 1;
}

/* Leave out a member whose value ends at END. Returns where to continue, or FAIL. */
static size_t cut(reader *r, members *m, size_t end)
{
    if (r->d[m->before] == ',') return edit(r, m->before, end, "", 0) ? end : FAIL;
    const size_t comma = space(r, end);
    if (comma >= r->n || r->d[comma] != ',') return fail(r, SHAPE); /* the only member */
    if (!edit(r, m->before, space(r, comma + 1), "", 0)) return FAIL;
    return end;
}

/* ---- Chat ---- */

static void count_text(reader *r, const acc *a)
{
    r->rec[R_USAGE] += tokens(a, a->raw - a->chars);
    r->rec[R_BOUND] += a->raw - a->bytes;
}

static void count_json(reader *r, const acc *a)
{
    const uint64_t length = a->raw - a->rend;
    r->rec[R_EXTRA] += tokens(a, length);
    r->rec[R_BOUND] += length + 5 * (a->wide + a->del) + 6 * a->supp;
}

/* {"type": "text", "text": ...}, plus cache_control if CACHE. */
static size_t text_part(reader *r, size_t i, acc *a, int cache)
{
    if (i >= r->n || r->d[i] != '{') return fail(r, SHAPE);
    if (!open_(r)) return FAIL;
    members m = begin(r);
    int step, found = 0;
    i++;
    while ((step = next(r, &m, i)) > 0) {
        i = r->at;
        if (IS("type")) {
            i = literal(r, i, "\"text\"", 6);
            found |= 1;
        } else if (IS("text")) {
            if (r->d[i] != '"') return fail(r, SHAPE);
            i = string(r, i + 1, a);
            found |= 2;
        } else if (cache && IS("cache_control")) {
            r->cache = 1;
            i = value(r, i, NULL, ANY, 0);
        } else return fail(r, FIELD);
        if (i == FAIL) return FAIL;
    }
    if (step < 0) return FAIL;
    return found == 3 ? r->at : fail(r, SHAPE);
}

/* Iterate over an array: I is '[' or the end of an element. Returns the next element, or 0 after ']'. */
static size_t element(reader *r, size_t i, int first)
{
    i = space(r, first ? i + 1 : i);
    if (i < r->n && r->d[i] == ']') { r->at = i + 1; r->depth--; return 0; }
    if (first) return i;
    if (i >= r->n || r->d[i] != ',') return fail(r, SYNTAX);
    return space(r, i + 1);
}
#define ELEMENTS(i) for (int first_ = 1; (i = element(r, i, first_)) != 0; first_ = 0)

static size_t tool_call(reader *r, size_t i, acc *a, int function)
{
    if (i >= r->n || r->d[i] != '{') return fail(r, SHAPE);
    if (!open_(r)) return FAIL;
    members m = begin(r);
    int step, count = 0;
    i++;
    while ((step = next(r, &m, i)) > 0) {
        i = r->at;
        a->raw += m.end - m.key + 4;
        if (!function && IS("function")) i = tool_call(r, i, a, 1);
        else if (function ? IS("name") || IS("arguments") : IS("id") || IS("type")) {
            if (r->d[i] != '"') return fail(r, SHAPE);
            a->raw += 2;
            i = string(r, i + 1, a);
        } else return fail(r, FIELD);
        if (i == FAIL) return FAIL;
        count++;
    }
    if (step < 0) return FAIL;
    if (count != (function ? 2 : 3)) return fail(r, SHAPE);
    a->raw += 2 + 2 * (uint64_t)(count - 1);
    return r->at;
}

static size_t chat_message(reader *r, size_t i)
{
    if (i >= r->n || r->d[i] != '{') return fail(r, SHAPE);
    if (!open_(r)) return FAIL;
    members m = begin(r);
    enum { SYSTEM = 1, USER, ASSISTANT, TOOL };
    int step, role = 0, null = 0, list = 0;
    i++;
    r->rec[R_BOUND] += 32;
    while ((step = next(r, &m, i)) > 0) {
        i = r->at;
        const uint8_t c = r->d[i];
        if (IS("role")) {
            if (c != '"') return fail(r, SHAPE);
            const size_t end = word(r, i + 1);
            if (end == FAIL) return FAIL;
            role = WORD(i + 1, end, "user") ? USER : WORD(i + 1, end, "assistant") ? ASSISTANT
                : WORD(i + 1, end, "tool") ? TOOL : WORD(i + 1, end, "system") ? SYSTEM : 0;
            if (!role) return fail(r, SHAPE);
            r->rec[R_BOUND] += end - i - 1;
            i = end + 1;
        } else if (IS("content")) {
            if (c == '"') {
                acc a = {0};
                if ((i = string(r, i + 1, &a)) == FAIL) return FAIL;
                count_text(r, &a);
            } else if (c == '[') {
                list = 1;
                if (!open_(r)) return FAIL;
                ELEMENTS(i) {
                    acc a = {0};
                    if (i == FAIL || (i = text_part(r, i, &a, 0)) == FAIL) return FAIL;
                    count_text(r, &a);
                }
                i = r->at;
            } else {
                null = 1;
                if ((i = literal(r, i, "null", 4)) == FAIL || (i = cut(r, &m, i)) == FAIL) return FAIL;
            }
        } else if (IS("tool_calls")) {
            if (c != '[') return fail(r, SHAPE);
            if (!open_(r)) return FAIL;
            acc a = {.raw = 2};
            ELEMENTS(i) {
                if (!first_) a.raw += 2;
                if (i == FAIL || (i = tool_call(r, i, &a, 0)) == FAIL) return FAIL;
            }
            i = r->at;
            count_json(r, &a);
        } else if (IS("tool_call_id") || IS("name") || IS("reasoning_content")) {
            if (c != '"') return fail(r, SHAPE);
            acc a = {0};
            if ((i = string(r, i + 1, &a)) == FAIL) return FAIL;
            r->rec[R_BOUND] += a.raw - a.bytes;
        } else return fail(r, FIELD);
    }
    if (step < 0) return FAIL;
    if (!role || (null && role != ASSISTANT) || (list && role == TOOL)) return fail(r, SHAPE);
    return r->at;
}

static const char USAGE_ON[] = "\"include_usage\":true";

static size_t stream_options(reader *r, size_t i)
{
    if (r->d[i] != '{' || !open_(r)) return fail(r, SHAPE);
    const size_t inside = i + 1;
    members m = begin(r);
    int step, found = 0;
    i++;
    while ((step = next(r, &m, i)) > 0) {
        i = r->at;
        if (IS("include_usage")) {
            found = 1;
            if (r->d[i] == 't') {
                r->rec[R_WANTS_USAGE] = 1;
                i = literal(r, i, "true", 4);
            } else {
                const size_t end = literal(r, i, "false", 5);
                if (end == FAIL || !edit(r, i, end, "true", 4)) return FAIL;
                i = end;
            }
        } else if (IS("include_obfuscation")) i = value(r, i, NULL, ANY, 0);
        else return fail(r, FIELD);
        if (i == FAIL) return FAIL;
    }
    if (step < 0) return FAIL;
    if (!found) {
        /* Nothing in here was edited, so inserting at the start is still in order. */
        if (!edit(r, inside, inside, USAGE_ON, sizeof USAGE_ON - 1)) return FAIL;
        if (!m.first && !put(r, (const uint8_t *)",", 1)) return FAIL;
    }
    return r->at;
}

/* ---- Messages ---- */

typedef struct { acc text; uint64_t parts, usage, bound; } view;

/* Add a nonempty text to a view that joins them with newlines. */
static void join(view *v, const acc *a)
{
    if (a->raw == 0) return;
    v->text.raw += v->parts++ > 0;
    add(&v->text, a);
}

static void count_view(view *v, uint64_t role)
{
    if (!v->parts) return;
    v->usage += tokens(&v->text, v->text.raw - v->text.chars);
    v->bound += 32 + role + v->text.raw - v->text.bytes;
}

/* A string or an array of text parts. */
static size_t texts(reader *r, size_t i, view *v)
{
    if (r->d[i] == '"') {
        acc a = {0};
        if ((i = string(r, i + 1, &a)) == FAIL) return FAIL;
        join(v, &a);
        return i;
    }
    if (r->d[i] != '[') return fail(r, SHAPE);
    if (!open_(r)) return FAIL;
    ELEMENTS(i) {
        acc a = {0};
        if (i == FAIL || (i = text_part(r, i, &a, 1)) == FAIL) return FAIL;
        join(v, &a);
    }
    return r->at;
}

static size_t claude_block(reader *r, size_t i, view *user, view *tools)
{
    if (i >= r->n || r->d[i] != '{') return fail(r, SHAPE);
    if (!open_(r)) return FAIL;
    members m = begin(r);
    enum { TEXT = 1, TOOL_USE, TOOL_RESULT, THINKING };
    int step, type = 0, has_text = 0, has_content = 0;
    acc a = {0};
    view result = {0};
    i++;
    while ((step = next(r, &m, i)) > 0) {
        i = r->at;
        if (IS("type")) {
            if (r->d[i] != '"') return fail(r, SHAPE);
            const size_t end = word(r, i + 1);
            if (end == FAIL) return FAIL;
            type = WORD(i + 1, end, "text") ? TEXT : WORD(i + 1, end, "tool_use") ? TOOL_USE
                : WORD(i + 1, end, "tool_result") ? TOOL_RESULT
                : WORD(i + 1, end, "thinking") || WORD(i + 1, end, "redacted_thinking") ? THINKING : 0;
            if (!type) return fail(r, SHAPE);
            i = end + 1;
        } else if (IS("text")) {
            if (r->d[i] != '"') return fail(r, SHAPE);
            has_text = 1;
            i = string(r, i + 1, &a);
        } else if (IS("content")) {
            has_content = 1;
            i = texts(r, i, &result);
        } else if (IS("id") || IS("name") || IS("input") || IS("tool_use_id") || IS("is_error") || IS("cache_control")
                   || IS("thinking") || IS("signature") || IS("data")) i = value(r, i, NULL, ANY, 0);
        else return fail(r, FIELD);
        if (i == FAIL) return FAIL;
    }
    if (step < 0) return FAIL;
    if (!type || has_text != (type == TEXT) || (has_content && type != TOOL_RESULT)) return fail(r, SHAPE);
    join(user, &a);
    count_view(&result, 4);
    tools->usage += result.usage; tools->bound += result.bound;
    return r->at;
}

static size_t claude_message(reader *r, size_t i)
{
    if (i >= r->n || r->d[i] != '{') return fail(r, SHAPE);
    if (!open_(r)) return FAIL;
    members m = begin(r);
    int step, role = 0;
    view user = {0}, tools = {0};
    i++;
    while ((step = next(r, &m, i)) > 0) {
        i = r->at;
        const uint8_t c = r->d[i];
        if (IS("role")) {
            if (c != '"') return fail(r, SHAPE);
            const size_t end = word(r, i + 1);
            if (end == FAIL) return FAIL;
            role = WORD(i + 1, end, "user") ? 1 : WORD(i + 1, end, "assistant") ? 2 : 0;
            if (!role) return fail(r, SHAPE);
            i = end + 1;
        } else if (IS("content")) {
            if (c == '"') {
                if ((i = texts(r, i, &user)) == FAIL) return FAIL;
            } else if (c == '[') {
                if (!open_(r)) return FAIL;
                ELEMENTS(i) if (i == FAIL || (i = claude_block(r, i, &user, &tools)) == FAIL) return FAIL;
                i = r->at;
            } else return fail(r, SHAPE);
        } else return fail(r, FIELD);
    }
    if (step < 0) return FAIL;
    if (!role) return fail(r, SHAPE);
    if (role == 1) {
        count_view(&user, 4);
        r->rec[R_USAGE] += user.usage + tools.usage;
        r->rec[R_BOUND] += user.bound + tools.bound;
    }
    return r->at;
}

/* ---- the request ---- */

static size_t messages(reader *r, size_t i, int claude)
{
    if (r->d[i] != '[' || !open_(r)) return fail(r, SHAPE);
    size_t count = 0;
    const int cache = r->cache;
    ELEMENTS(i) {
        if (i == FAIL || (i = claude ? claude_message(r, i) : chat_message(r, i)) == FAIL) return FAIL;
        count++;
    }
    if (!count) return fail(r, SHAPE);
    if (claude) r->cache = cache; /* admission does not look for it in here */
    return r->at;
}

static size_t tools(reader *r, size_t i, int claude)
{
    if (r->d[i] != '[' || !open_(r)) return fail(r, SHAPE);
    acc a = {.raw = 2};
    r->rec[R_TOOLS_AT] = i;
    ELEMENTS(i) {
        if (!first_) a.raw += 2;
        if (i == FAIL) return FAIL;
        if ((i = value(r, i, &a, claude ? CLAUDE_TOOL : CHAT_TOOL, claude ? 0 : IN_CHAT_TOOLS)) == FAIL) return FAIL;
        r->rec[R_TOOLS]++;
    }
    r->rec[R_TOOLS_END] = r->at;
    count_json(r, &a);
    return r->at;
}

/* TABLE holds one entry per alias: two little-endian u16 sizes, the alias and its replacement JSON. */
static size_t model(reader *r, size_t i)
{
    if (r->d[i] != '"') return fail(r, MODEL);
    const size_t end = word(r, i + 1), size = end - i - 1;
    if (end == FAIL) return FAIL;
    size_t at = 0;
    for (uint64_t entry = 0; r->table_len - at >= 4; entry++) {
        const uint8_t *t = r->table + at;
        const size_t alias = t[0] | t[1] << 8, name = t[2] | t[3] << 8;
        if (r->table_len - at - 4 < alias + name) break;
        if (alias == size && !memcmp(t + 4, r->d + i + 1, size)) {
            r->rec[R_ENTRY] = entry;
            return edit(r, i, end + 1, t + 4 + alias, name) ? end + 1 : FAIL;
        }
        at += 4 + alias + name;
    }
    return fail(r, MODEL);
}

static size_t positive(reader *r, size_t i, uint64_t *out)
{
    uint64_t v = 0;
    const size_t start = i;
    for (; is_digit(r, i) && i - start < 15; i++) v = v * 10 + (r->d[i] - '0');
    if (i == start || r->d[start] == '0' || (i < r->n && (is_digit(r, i) || r->d[i] == '.' || (r->d[i] | 32) == 'e')))
        return fail(r, NUMBER);
    *out = v;
    return i;
}

enum { S_MODEL = 1, S_MESSAGES = 2, S_STREAM = 4, S_OPTIONS = 8, S_CHOICE = 16, S_OVERHEAD = 32 };

static size_t request(reader *r, size_t i, int claude)
{
    if (i >= r->n || r->d[i] != '{') return fail(r, SHAPE);
    if (!open_(r)) return FAIL;
    members m = begin(r);
    uint64_t *rec = r->rec, seen = 0;
    int step;
    i++;
    while ((step = next(r, &m, i)) > 0) {
        i = r->at;
        const uint8_t c = r->d[i];
        if (c == 'n') return fail(r, FIELD); /* unset options have their own rules */
        if (IS("model")) { seen |= S_MODEL; i = model(r, i); }
        else if (IS("messages")) { seen |= S_MESSAGES; i = messages(r, i, claude); }
        else if (IS("stream")) {
            seen |= S_STREAM;
            rec[R_STREAM] = c == 't';
            i = c == 't' ? literal(r, i, "true", 4) : literal(r, i, "false", 5);
            if (i != FAIL && c != 't' && !claude) i = cut(r, &m, i);
        } else if (IS("tools")) { seen |= S_OVERHEAD; i = tools(r, i, claude); }
        else if (IS("tool_choice") || (!claude && IS("response_format"))) {
            if (IS("tool_choice")) seen |= S_CHOICE | S_OVERHEAD;
            acc a = {0};
            if ((i = value(r, i, &a, ANY, 0)) == FAIL) return FAIL;
            count_json(r, &a);
        } else if (IS("max_tokens")) i = positive(r, i, &rec[R_MAX]);
        else if (claude) {
            if (!(IS("system") || IS("temperature") || IS("top_p") || IS("top_k") || IS("stop_sequences") || IS("metadata")
                  || IS("thinking") || IS("service_tier"))) return fail(r, FIELD);
            if (IS("system")) {
                view v = {0};
                if ((i = texts(r, i, &v)) == FAIL) return FAIL;
                count_view(&v, 6);
                rec[R_USAGE] += v.usage;
                rec[R_BOUND] += v.bound;
            } else i = value(r, i, NULL, ANY, 0);
        } else if (IS("stream_options")) { seen |= S_OPTIONS; i = stream_options(r, i); }
        else if (IS("max_completion_tokens")) i = positive(r, i, &rec[R_MAX_COMPLETION]);
        else if (IS("n")) i = positive(r, i, &rec[R_N]);
        else if (IS("temperature") || IS("top_p") || IS("stop") || IS("presence_penalty") || IS("frequency_penalty")
                 || IS("logit_bias") || IS("logprobs") || IS("top_logprobs") || IS("seed") || IS("parallel_tool_calls")
                 || IS("service_tier") || IS("store") || IS("prompt_cache_key") || IS("safety_identifier") || IS("user"))
            i = value(r, i, NULL, ANY, 0);
        else return fail(r, FIELD);
        if (i == FAIL) return FAIL;
    }
    if (step < 0) return FAIL;
    if ((seen & 3) != 3) return fail(r, FIELD);
    const size_t end = r->at;
    if (seen & S_OVERHEAD) rec[R_BOUND] += 1024;
    rec[R_CACHE] = (uint64_t)r->cache;
    rec[R_SEEN] = seen;
    if (!claude) {
        if (r->cache || ((seen & S_CHOICE) && !rec[R_TOOLS]) || ((seen & S_OPTIONS) && !rec[R_STREAM])) return fail(r, SHAPE);
        if (rec[R_STREAM] && !(seen & S_OPTIONS)) {
            static const char option[] = ",\"stream_options\":{\"include_usage\":true}";
            if (!edit(r, end - 1, end - 1, option, sizeof option - 1)) return FAIL;
        }
    }
    return end;
}

/* The length of the upstream body in OUT, or -reason to leave the request to Python. */
static int64_t prepare(const uint8_t *raw, size_t raw_len, const uint8_t *table, size_t table_len, int claude,
                       uint8_t *out, size_t out_len, uint64_t *rec, uint64_t *scratch)
{
    if (raw_len > MAX_RAW) return -SPACE;
    memset(rec, 0, REC_WORDS * sizeof *rec);
    reader r = {.d = raw, .n = raw_len, .table = table, .table_len = table_len, .out = out, .out_len = out_len,
                .rec = rec, .scratch = scratch, .keys_len = SCRATCH_WORDS / 2};
    size_t i = request(&r, space(&r, 0), claude);
    if (i != FAIL && space(&r, i) != raw_len) i = fail(&r, SYNTAX);
    if (i == FAIL || !put(&r, raw + r.copied, i - r.copied)) return -(int64_t)r.error;
    return (int64_t)r.used;
}

/* prepare_v1(messages_api, table, raw) -> (body, *numbers), or an int saying why it was declined. */
PyObject *forgebench_prepare(PyObject *Py_UNUSED(module), PyObject *args)
{
    int claude;
    PyObject *table, *raw;
    if (!PyArg_ParseTuple(args, "pSS", &claude, &table, &raw)) return NULL;
    const uint8_t *entries = (const uint8_t *)PyBytes_AS_STRING(table), *data = (const uint8_t *)PyBytes_AS_STRING(raw);
    const size_t table_len = (size_t)PyBytes_GET_SIZE(table), size = (size_t)PyBytes_GET_SIZE(raw);
    if (size > MAX_RAW) return PyLong_FromLong(-SPACE);
    /* The replacement model name is part of the table, and at most 64 KiB. */
    const size_t room = size + (table_len < 65536 ? table_len : 65536) + OUT_SLACK;
    PyObject *body = PyBytes_FromStringAndSize(NULL, (Py_ssize_t)room);
    if (body == NULL) return NULL;
    uint8_t *out = (uint8_t *)PyBytes_AS_STRING(body);
    uint64_t rec[REC_WORDS], scratch[SCRATCH_WORDS];
    int64_t used;
    if (size >= RELEASE_BYTES) {
        Py_BEGIN_ALLOW_THREADS
        used = prepare(data, size, entries, table_len, claude, out, room, rec, scratch);
        Py_END_ALLOW_THREADS
    } else used = prepare(data, size, entries, table_len, claude, out, room, rec, scratch);
    if (used <= 0) {
        Py_DECREF(body);
        return PyLong_FromLongLong(used);
    }
    if (_PyBytes_Resize(&body, (Py_ssize_t)used) < 0) return NULL;
    PyObject *result = PyTuple_New(1 + REC_WORDS);
    if (result == NULL) {
        Py_DECREF(body);
        return NULL;
    }
    PyTuple_SET_ITEM(result, 0, body);
    for (int k = 0; k < REC_WORDS; k++) {
        PyObject *number = PyLong_FromUnsignedLongLong(rec[k]);
        if (number == NULL) {
            Py_DECREF(result);
            return NULL;
        }
        PyTuple_SET_ITEM(result, 1 + k, number);
    }
    return result;
}
