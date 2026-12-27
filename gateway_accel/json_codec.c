/* JSON for large request bodies. Both functions handle only common values and
   return NotImplemented for everything else, including every invalid input,
   so the caller's existing codec decides all errors and unusual cases.

   decode_v1(bytes) builds the value msgspec does. It leaves out integers beyond
   64 bits, negative zero, overflowing floats, lone surrogates, invalid UTF-8
   and deep nesting. encode_v1(value) writes the bytes msgspec does. It leaves
   out other types and subclasses, floats that encoders format differently,
   lone surrogates, deep nesting (so cycles too) and very many entries.

   Neither function runs Python code while it holds a borrowed reference. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include <math.h>
#include <stdint.h>
#include <string.h>
#include "json_codec.h"

#define MAX_DEPTH 96
#define MAX_ENTRIES 262144
#define BLOCK 16

/* Bit i * MASK_STEP of a mask is set when byte i needs attention. */
#if defined(__aarch64__) && defined(__ARM_NEON)
#include <arm_neon.h>
#define MASK_STEP 4
typedef uint8x16_t block;
static inline block load(const void *p) { return vld1q_u8(p); }
static inline void store(void *p, block v) { vst1q_u8(p, v); }
static inline block special(block v)
{
    return vorrq_u8(vcltq_u8(v, vdupq_n_u8(0x20)),
                    vorrq_u8(vceqq_u8(v, vdupq_n_u8('"')), vceqq_u8(v, vdupq_n_u8('\\'))));
}
static inline block high(block v) { return vcgeq_u8(v, vdupq_n_u8(0x80)); }
static inline uint64_t mask_of(block v)
{
    return vget_lane_u64(vreinterpret_u64_u8(vshrn_n_u16(vreinterpretq_u16_u8(v), 4)), 0)
        & 0x1111111111111111ull;
}
static inline int any(block v) { return vmaxvq_u8(v) != 0; }
#elif defined(__SSE2__)
#include <emmintrin.h>
#define MASK_STEP 1
typedef __m128i block;
static inline block load(const void *p) { return _mm_loadu_si128(p); }
static inline void store(void *p, block v) { _mm_storeu_si128(p, v); }
static inline block special(block v)
{
    return _mm_or_si128(_mm_cmpeq_epi8(_mm_min_epu8(v, _mm_set1_epi8(0x1f)), v),
                        _mm_or_si128(_mm_cmpeq_epi8(v, _mm_set1_epi8('"')),
                                     _mm_cmpeq_epi8(v, _mm_set1_epi8('\\'))));
}
static inline block high(block v) { return _mm_cmplt_epi8(v, _mm_setzero_si128()); }
static inline uint64_t mask_of(block v) { return (uint64_t)(unsigned)_mm_movemask_epi8(v); }
static inline int any(block v) { return _mm_movemask_epi8(v) != 0; }
#else
#define MASK_STEP 1
typedef struct { unsigned char b[BLOCK]; } block;
static inline block load(const void *p) { block v; memcpy(&v, p, BLOCK); return v; }
static inline void store(void *p, block v) { memcpy(p, &v, BLOCK); }
static inline block special(block v)
{
    for (int i = 0; i < BLOCK; i++) v.b[i] = v.b[i] < 0x20 || v.b[i] == '"' || v.b[i] == '\\';
    return v;
}
static inline block high(block v) { for (int i = 0; i < BLOCK; i++) v.b[i] >>= 7; return v; }
static inline uint64_t mask_of(block v)
{
    uint64_t m = 0;
    for (int i = 0; i < BLOCK; i++) m |= (uint64_t)(v.b[i] != 0) << i;
    return m;
}
static inline int any(block v) { return mask_of(v) != 0; }
#endif

static inline int first(uint64_t mask) { return __builtin_ctzll(mask) / MASK_STEP; }

/* ---- decoding ---- */

typedef struct {
    const unsigned char *p, *end;
    unsigned char *scratch; /* as large as the input, allocated for the first escape */
    Py_ssize_t size;
    PyObject **keys;
} Reader;

/* Every reader below returns NULL without an exception to decline the input. */

static inline void skip_space(Reader *r)
{
    while (r->p < r->end && (*r->p == ' ' || *r->p == '\n' || *r->p == '\r' || *r->p == '\t')) r->p++;
}

static int hex4(const unsigned char *p, unsigned *out)
{
    unsigned value = 0;
    for (int i = 0; i < 4; i++) {
        unsigned c = p[i];
        if (c >= '0' && c <= '9') c -= '0';
        else if ((c | 0x20) >= 'a' && (c | 0x20) <= 'f') c = (c | 0x20) - 'a' + 10;
        else return 0;
        value = value << 4 | c;
    }
    *out = value;
    return 1;
}

static const unsigned char UNESCAPE[256] = {
    ['"'] = '"', ['\\'] = '\\', ['/'] = '/', ['b'] = '\b', ['f'] = '\f', ['n'] = '\n', ['r'] = '\r', ['t'] = '\t',
};

static PyObject *make_text(Reader *r, const unsigned char *text, Py_ssize_t size, int ascii, int key)
{
    PyObject **slot = NULL;
    if (ascii && key && size > 0 && size <= 32) {
        uint32_t hash = (uint32_t)size;
        for (Py_ssize_t i = 0; i < size; i++) hash = (hash ^ text[i]) * 16777619u;
        slot = &r->keys[(hash ^ hash >> 15) % KEY_SLOTS];
        if (*slot != NULL && PyUnicode_GET_LENGTH(*slot) == size
            && memcmp(PyUnicode_1BYTE_DATA(*slot), text, (size_t)size) == 0)
            return Py_NewRef(*slot);
    }
    PyObject *value;
    if (ascii && size > 1) {
        value = PyUnicode_New(size, 127);
        if (value != NULL) memcpy(PyUnicode_1BYTE_DATA(value), text, (size_t)size);
    } else {
        value = PyUnicode_DecodeUTF8((const char *)text, size, NULL);
        if (value == NULL && PyErr_ExceptionMatches(PyExc_UnicodeDecodeError)) PyErr_Clear();
    }
    if (slot != NULL && value != NULL) Py_XSETREF(*slot, Py_NewRef(value));
    return value;
}

/* Read a string after its opening quote. */
static PyObject *read_string(Reader *r, int key)
{
    const unsigned char *p = r->p, *const start = p, *const end = r->end;
    int ascii = 1;
    /* Most strings hold no escapes, so look for the end before copying. */
    for (;;) {
        if (end - p >= BLOCK) {
            const block v = load(p);
            const uint64_t mask = mask_of(special(v));
            if (mask == 0) {
                ascii &= !any(high(v));
                p += BLOCK;
                continue;
            }
            const int skip = first(mask);
            for (int i = 0; i < skip; i++) ascii &= p[i] < 0x80;
            p += skip;
        } else {
            while (p < end && *p != '"' && *p != '\\' && *p >= 0x20) ascii &= *p++ < 0x80;
            if (p == end) return NULL;
        }
        break;
    }
    if (*p == '"') {
        r->p = p + 1;
        return make_text(r, start, p - start, ascii, key);
    }
    if (r->scratch == NULL) {
        r->scratch = PyMem_Malloc((size_t)r->size + 2 * BLOCK);
        if (r->scratch == NULL) return PyErr_NoMemory();
    }
    /* No escape grows as UTF-8, so the output never passes the input's length.
       A block store writes at most BLOCK bytes beyond it. */
    unsigned char *out = r->scratch;
    memcpy(out, start, (size_t)(p - start));
    out += p - start;
    for (;;) {
        /* Step through the input in whole blocks, so that finding the next one
           never waits for this one's escapes. DONE counts the bytes already used. */
        int done = 0;
        while (end - p >= 2 * BLOCK) { /* loads may start one byte into the next block */
            const block v = load(p);
            uint64_t mask = mask_of(special(v)) >> done * MASK_STEP << done * MASK_STEP;
            /* This may include bytes after the closing quote. That only costs speed. */
            ascii &= !any(high(v));
            int stop = 0;
            while (mask) {
                const int at = first(mask);
                store(out, load(p + done));
                out += at - done;
                done = at;
                const unsigned char plain = p[at] == '\\' ? UNESCAPE[p[at + 1]] : 0;
                if (!plain) {
                    stop = 1;
                    break;
                }
                *out++ = plain;
                done += 2;
                mask &= ~(((uint64_t)1 << at * MASK_STEP) * (1 | 1 << MASK_STEP));
            }
            if (stop) break;
            if (done < BLOCK) {
                store(out, load(p + done));
                out += BLOCK - done;
                done = BLOCK;
            }
            done -= BLOCK;
            p += BLOCK;
        }
        p += done;
        while (p < end && *p != '"' && *p != '\\' && *p >= 0x20) {
            ascii &= *p < 0x80;
            *out++ = *p++;
        }
        if (p == end) return NULL;
        if (*p == '"') {
            r->p = p + 1;
            return make_text(r, r->scratch, out - r->scratch, ascii, key);
        }
        if (*p != '\\' || end - p < 2) return NULL;
        const unsigned char plain = UNESCAPE[p[1]];
        if (plain) {
            *out++ = plain;
            p += 2;
            continue;
        }
        unsigned c, low;
        if (p[1] != 'u' || end - p < 6 || !hex4(p + 2, &c)) return NULL;
        p += 6;
        if (c >= 0xD800 && c <= 0xDFFF) {
            if (c >= 0xDC00 || end - p < 6 || p[0] != '\\' || p[1] != 'u' || !hex4(p + 2, &low)
                || low < 0xDC00 || low > 0xDFFF)
                return NULL;
            p += 6;
            c = 0x10000 + ((c - 0xD800) << 10) + (low - 0xDC00);
            *out++ = (unsigned char)(0xF0 | c >> 18);
            *out++ = (unsigned char)(0x80 | (c >> 12 & 0x3F));
            *out++ = (unsigned char)(0x80 | (c >> 6 & 0x3F));
            *out++ = (unsigned char)(0x80 | (c & 0x3F));
            ascii = 0;
        } else if (c >= 0x800) {
            *out++ = (unsigned char)(0xE0 | c >> 12);
            *out++ = (unsigned char)(0x80 | (c >> 6 & 0x3F));
            *out++ = (unsigned char)(0x80 | (c & 0x3F));
            ascii = 0;
        } else if (c >= 0x80) {
            *out++ = (unsigned char)(0xC0 | c >> 6);
            *out++ = (unsigned char)(0x80 | (c & 0x3F));
            ascii = 0;
        } else {
            *out++ = (unsigned char)c;
        }
    }
}

static inline int at_digit(const Reader *r, const unsigned char *p) { return p < r->end && *p >= '0' && *p <= '9'; }

static PyObject *read_number(Reader *r)
{
    const unsigned char *const start = r->p, *p = start;
    const int negative = *p == '-';
    p += negative;
    if (!at_digit(r, p)) return NULL;
    const unsigned char *const digits = p;
    uint64_t value = 0;
    int wide = 0;
    if (*p == '0') {
        p++;
        if (at_digit(r, p)) return NULL;
    } else {
        for (; at_digit(r, p); p++) {
            const unsigned d = *p - '0';
            if (value > (UINT64_MAX - d) / 10) wide = 1;
            else value = value * 10 + d;
        }
    }
    if (p == r->end || (*p != '.' && *p != 'e' && *p != 'E')) {
        r->p = p;
        if (wide || (negative && (*digits == '0' || value > (uint64_t)INT64_MAX))) return NULL;
        return negative ? PyLong_FromLongLong(-(long long)value) : PyLong_FromUnsignedLongLong(value);
    }
    if (*p == '.') {
        p++;
        if (!at_digit(r, p)) return NULL;
        while (at_digit(r, p)) p++;
    }
    if (p < r->end && (*p == 'e' || *p == 'E')) {
        p++;
        if (p < r->end && (*p == '+' || *p == '-')) p++;
        if (!at_digit(r, p)) return NULL;
        while (at_digit(r, p)) p++;
    }
    char token[64];
    const size_t size = (size_t)(p - start);
    if (size >= sizeof token) return NULL;
    memcpy(token, start, size);
    token[size] = 0;
    r->p = p;
    const double number = PyOS_string_to_double(token, NULL, NULL);
    if (number == -1.0 && PyErr_Occurred()) return NULL;
    return isfinite(number) ? PyFloat_FromDouble(number) : NULL;
}

static PyObject *read_value(Reader *r, int depth);

static PyObject *read_object(Reader *r, int depth)
{
    PyObject *object = PyDict_New();
    if (object == NULL) return NULL;
    skip_space(r);
    if (r->p < r->end && *r->p == '}') {
        r->p++;
        return object;
    }
    for (;;) {
        if (r->p == r->end || *r->p != '"') break;
        r->p++;
        PyObject *key = read_string(r, 1);
        if (key == NULL) break;
        skip_space(r);
        PyObject *value = NULL;
        if (r->p < r->end && *r->p == ':') {
            r->p++;
            value = read_value(r, depth);
        }
        const int failed = value == NULL || PyDict_SetItem(object, key, value) < 0;
        Py_DECREF(key);
        Py_XDECREF(value);
        if (failed) break;
        skip_space(r);
        if (r->p == r->end) break;
        const unsigned char c = *r->p++;
        if (c == '}') return object;
        if (c != ',') break;
        skip_space(r);
    }
    Py_DECREF(object);
    return NULL;
}

static PyObject *read_array(Reader *r, int depth)
{
    PyObject *list = PyList_New(0);
    if (list == NULL) return NULL;
    skip_space(r);
    if (r->p < r->end && *r->p == ']') {
        r->p++;
        return list;
    }
    for (;;) {
        PyObject *value = read_value(r, depth);
        const int failed = value == NULL || PyList_Append(list, value) < 0;
        Py_XDECREF(value);
        if (failed) break;
        skip_space(r);
        if (r->p == r->end) break;
        const unsigned char c = *r->p++;
        if (c == ']') return list;
        if (c != ',') break;
    }
    Py_DECREF(list);
    return NULL;
}

static PyObject *read_word(Reader *r, const char *word, size_t size, PyObject *value)
{
    if ((size_t)(r->end - r->p) < size || memcmp(r->p, word, size) != 0) return NULL;
    r->p += size;
    return Py_NewRef(value);
}

static PyObject *read_value(Reader *r, int depth)
{
    skip_space(r);
    if (r->p == r->end) return NULL;
    switch (*r->p) {
    case '"': r->p++; return read_string(r, 0);
    case '{': r->p++; return depth ? read_object(r, depth - 1) : NULL;
    case '[': r->p++; return depth ? read_array(r, depth - 1) : NULL;
    case 't': return read_word(r, "true", 4, Py_True);
    case 'f': return read_word(r, "false", 5, Py_False);
    case 'n': return read_word(r, "null", 4, Py_None);
    default: return read_number(r);
    }
}

PyObject *forgebench_json_decode(PyObject *module, PyObject *raw)
{
    if (!PyBytes_CheckExact(raw)) Py_RETURN_NOTIMPLEMENTED;
    Reader r = {
        .p = (const unsigned char *)PyBytes_AS_STRING(raw), .size = PyBytes_GET_SIZE(raw),
        .keys = PyModule_GetState(module),
    };
    r.end = r.p + r.size;
    PyObject *value = read_value(&r, MAX_DEPTH);
    PyMem_Free(r.scratch);
    if (value != NULL) {
        skip_space(&r);
        if (r.p == r.end) return value;
        Py_DECREF(value);
    }
    if (PyErr_Occurred()) return NULL;
    Py_RETURN_NOTIMPLEMENTED;
}

/* ---- encoding ---- */

typedef struct {
    PyObject *bytes;
    unsigned char *out, *end;
    Py_ssize_t entries;
} Writer;

/* Every writer below returns 1 on success, 0 to decline and -1 with an exception. */

#define SLACK 256 /* a block of escapes writes 6 * BLOCK bytes, and a load copies BLOCK more */

static int grow(Writer *w, size_t need)
{
    const size_t used = (size_t)(w->out - (unsigned char *)PyBytes_AS_STRING(w->bytes));
    size_t size = (size_t)PyBytes_GET_SIZE(w->bytes);
    if (need > (size_t)PY_SSIZE_T_MAX / 4 || size > (size_t)PY_SSIZE_T_MAX / 4) {
        PyErr_NoMemory();
        return -1;
    }
    size = size * 2 > used + need ? size * 2 : used + need;
    if (_PyBytes_Resize(&w->bytes, (Py_ssize_t)size) < 0) return -1;
    w->out = (unsigned char *)PyBytes_AS_STRING(w->bytes) + used;
    w->end = (unsigned char *)PyBytes_AS_STRING(w->bytes) + size;
    return 1;
}

#define ROOM(w, need) ((size_t)((w)->end - (w)->out) >= (size_t)(need) || grow((w), (size_t)(need)) > 0)

static const char HEX[] = "0123456789abcdef";

static inline unsigned char *put_escape(unsigned char *out, unsigned c)
{
    *out++ = '\\';
    switch (c) {
    case '"': case '\\': *out++ = (unsigned char)c; return out;
    case '\b': *out++ = 'b'; return out;
    case '\t': *out++ = 't'; return out;
    case '\n': *out++ = 'n'; return out;
    case '\f': *out++ = 'f'; return out;
    case '\r': *out++ = 'r'; return out;
    }
    memcpy(out, "u00", 3);
    out[3] = (unsigned char)HEX[c >> 4];
    out[4] = (unsigned char)HEX[c & 15];
    return out + 5;
}

/* Load BLOCK characters as bytes, or report that one is not ASCII. */
static inline int narrow(int kind, const void *data, Py_ssize_t i, block *v)
{
    if (kind == PyUnicode_1BYTE_KIND) {
        *v = load((const Py_UCS1 *)data + i);
        return !any(high(*v));
    }
    unsigned char bytes[BLOCK];
    Py_UCS4 all = 0;
    if (kind == PyUnicode_2BYTE_KIND) {
        const Py_UCS2 *p = (const Py_UCS2 *)data + i;
        for (int j = 0; j < BLOCK; j++) { all |= p[j]; bytes[j] = (unsigned char)p[j]; }
    } else {
        const Py_UCS4 *p = (const Py_UCS4 *)data + i;
        for (int j = 0; j < BLOCK; j++) { all |= p[j]; bytes[j] = (unsigned char)p[j]; }
    }
    if (all >= 0x80) return 0;
    *v = load(bytes);
    return 1;
}

/* Inline this once per width, so that each copy reads one character size. */
static inline __attribute__((always_inline)) int write_text(
    Writer *w, int kind, const void *data, Py_ssize_t length, int ascii)
{
    /* Keep room for one byte per remaining character plus SLACK. Clean blocks
       use only their own share. Check again after each longer character. */
    if (length > PY_SSIZE_T_MAX / 8 || !ROOM(w, length + SLACK)) {
        if (!PyErr_Occurred()) PyErr_NoMemory();
        return -1;
    }
    unsigned char *out = w->out;
    *out++ = '"';
    Py_ssize_t i = 0, scalar = 0;
    while (i < length) {
        block v;
        if (length - i >= BLOCK && i >= scalar) {
            if (ascii) v = load((const Py_UCS1 *)data + i);
            if (ascii || narrow(kind, data, i, &v)) {
                uint64_t mask = mask_of(special(v));
                int done = 0;
                store(out, v);
                if (mask != 0) {
                    unsigned char bytes[2 * BLOCK]; /* the block, padded for loads after an escape */
                    store(bytes, v);
                    store(bytes + BLOCK, v);
                    do {
                        const int at = first(mask);
                        store(out, load(bytes + done));
                        out = put_escape(out + (at - done), bytes[at]);
                        done = at + 1;
                        mask &= mask - 1;
                    } while (mask);
                    store(out, load(bytes + done));
                }
                out += BLOCK - done;
                i += BLOCK;
                if (done) goto check;
                continue;
            }
            scalar = i + BLOCK; /* mixed text: write this block one character at a time */
        }
        const Py_UCS4 c = PyUnicode_READ(kind, data, i);
        i++;
        if (c < 0x80) {
            if (c >= 0x20 && c != '"' && c != '\\') {
                *out++ = (unsigned char)c;
                continue;
            }
            out = put_escape(out, c);
        } else if (c < 0x800) {
            *out++ = (unsigned char)(0xC0 | c >> 6);
            *out++ = (unsigned char)(0x80 | (c & 0x3F));
        } else if (c < 0x10000) {
            if (c >= 0xD800 && c <= 0xDFFF) return 0;
            *out++ = (unsigned char)(0xE0 | c >> 12);
            *out++ = (unsigned char)(0x80 | (c >> 6 & 0x3F));
            *out++ = (unsigned char)(0x80 | (c & 0x3F));
        } else {
            *out++ = (unsigned char)(0xF0 | c >> 18);
            *out++ = (unsigned char)(0x80 | (c >> 12 & 0x3F));
            *out++ = (unsigned char)(0x80 | (c >> 6 & 0x3F));
            *out++ = (unsigned char)(0x80 | (c & 0x3F));
        }
    check:
        if (w->end - out < length - i + SLACK / 2) {
            w->out = out;
            if (grow(w, (size_t)(length - i) + (size_t)(length - i) / 4 + SLACK) < 0) return -1;
            out = w->out;
        }
    }
    *out++ = '"';
    w->out = out;
    return 1;
}

static int write_string(Writer *w, PyObject *text)
{
    const Py_ssize_t length = PyUnicode_GET_LENGTH(text);
    const void *data = PyUnicode_DATA(text);
    if (PyUnicode_IS_ASCII(text)) return write_text(w, PyUnicode_1BYTE_KIND, data, length, 1);
    switch (PyUnicode_KIND(text)) {
    case PyUnicode_1BYTE_KIND: return write_text(w, PyUnicode_1BYTE_KIND, data, length, 0);
    case PyUnicode_2BYTE_KIND: return write_text(w, PyUnicode_2BYTE_KIND, data, length, 0);
    default: return write_text(w, PyUnicode_4BYTE_KIND, data, length, 0);
    }
}

static int write_ascii(Writer *w, const char *text, size_t size)
{
    if (!ROOM(w, size)) return -1;
    memcpy(w->out, text, size);
    w->out += size;
    return 1;
}

static int write_integer(Writer *w, PyObject *value)
{
    int overflow;
    const long long number = PyLong_AsLongLongAndOverflow(value, &overflow);
    if (number == -1 && PyErr_Occurred()) return -1;
    unsigned long long left;
    if (overflow < 0) return 0;
    if (overflow > 0) {
        left = PyLong_AsUnsignedLongLong(value);
        if (left == (unsigned long long)-1 && PyErr_Occurred()) {
            PyErr_Clear(); /* beyond 64 bits */
            return 0;
        }
    } else {
        left = number < 0 ? 0ull - (unsigned long long)number : (unsigned long long)number;
    }
    char digits[24], *p = digits + sizeof digits;
    do *--p = (char)('0' + left % 10); while (left /= 10);
    if (!overflow && number < 0) *--p = '-';
    return write_ascii(w, p, (size_t)(digits + sizeof digits - p));
}

static int write_float(Writer *w, double number)
{
    const double size = fabs(number);
    if (!isfinite(number) || (number != 0 && !(size >= 1e-4 && size < 1e16))) return 0;
    char *text = PyOS_double_to_string(number, 'r', 0, Py_DTSF_ADD_DOT_0, NULL);
    if (text == NULL) return -1;
    const int done = write_ascii(w, text, strlen(text));
    PyMem_Free(text);
    return done;
}

static int write_value(Writer *w, PyObject *value, int depth)
{
    int done;
    if (PyUnicode_CheckExact(value)) return write_string(w, value);
    if (PyDict_CheckExact(value)) {
        w->entries += PyDict_GET_SIZE(value);
        if (depth == 0 || w->entries > MAX_ENTRIES) return 0;
        PyObject *key, *item;
        Py_ssize_t position = 0;
        char before = '{';
        while (PyDict_Next(value, &position, &key, &item)) {
            if (!PyUnicode_CheckExact(key)) return 0;
            if (!ROOM(w, 1)) return -1;
            *w->out++ = (unsigned char)before;
            before = ',';
            if ((done = write_string(w, key)) <= 0) return done;
            if (!ROOM(w, 1)) return -1;
            *w->out++ = ':';
            if ((done = write_value(w, item, depth - 1)) <= 0) return done;
        }
        return before == '{' ? write_ascii(w, "{}", 2) : write_ascii(w, "}", 1);
    }
    if (PyList_CheckExact(value)) {
        const Py_ssize_t size = PyList_GET_SIZE(value);
        w->entries += size;
        if (depth == 0 || w->entries > MAX_ENTRIES) return 0;
        if (size == 0) return write_ascii(w, "[]", 2);
        for (Py_ssize_t i = 0; i < size; i++) {
            if (!ROOM(w, 1)) return -1;
            *w->out++ = i ? ',' : '[';
            if ((done = write_value(w, PyList_GET_ITEM(value, i), depth - 1)) <= 0) return done;
        }
        return write_ascii(w, "]", 1);
    }
    if (value == Py_None) return write_ascii(w, "null", 4);
    if (value == Py_True) return write_ascii(w, "true", 4);
    if (value == Py_False) return write_ascii(w, "false", 5);
    if (PyLong_CheckExact(value)) return write_integer(w, value);
    if (PyFloat_CheckExact(value)) return write_float(w, PyFloat_AS_DOUBLE(value));
    return 0;
}

PyObject *forgebench_json_encode(PyObject *Py_UNUSED(module), PyObject *value)
{
    Writer w = {.bytes = PyBytes_FromStringAndSize(NULL, 4096)};
    if (w.bytes == NULL) return NULL;
    w.out = (unsigned char *)PyBytes_AS_STRING(w.bytes);
    w.end = w.out + PyBytes_GET_SIZE(w.bytes);
    const int done = write_value(&w, value, MAX_DEPTH);
    if (done > 0) {
        _PyBytes_Resize(&w.bytes, w.out - (unsigned char *)PyBytes_AS_STRING(w.bytes));
        return w.bytes; /* NULL with an exception if that failed */
    }
    Py_XDECREF(w.bytes);
    if (done < 0) return NULL;
    Py_RETURN_NOTIMPLEMENTED;
}
