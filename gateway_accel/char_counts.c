/* Count non-ASCII characters by class without copying the string. Python
   supplies one class byte per code point and applies the pricing rules.
   count_v1 returns the UTF-8 byte length (surrogatepass), number of
   supplementary characters, number of surrogates and counts by class. */
#define PY_SSIZE_T_CLEAN
#include <Python.h>
#include "json_codec.h"

static PyObject *count(PyObject *Py_UNUSED(module), PyObject *args)
{
    PyObject *table, *text;
    int classes;
    if (!PyArg_ParseTuple(args, "SiU", &table, &classes, &text)) return NULL;
    if (PyBytes_GET_SIZE(table) != 0x110000 || classes < 1 || classes > 256) {
        PyErr_SetString(PyExc_ValueError, "expected one class for each code point and at most 256 classes");
        return NULL;
    }
    const unsigned char *class_of = (const unsigned char *)PyBytes_AS_STRING(table);
    const Py_ssize_t length = PyUnicode_GET_LENGTH(text);
    const int kind = PyUnicode_KIND(text);
    const void *data = PyUnicode_DATA(text);
    if (length > PY_SSIZE_T_MAX / 4) {
        PyErr_SetString(PyExc_OverflowError, "text length exceeds the UTF-8 size limit");
        return NULL;
    }
    Py_ssize_t utf8_size = length, supplementary = 0, surrogates = 0;
    Py_ssize_t characters[256] = {0};

    for (Py_ssize_t i = 0; i < length; i++) {
        const Py_UCS4 c = PyUnicode_READ(kind, data, i);
        if (c < 0x80) continue;
        utf8_size += 1 + (c >= 0x800) + (c >= 0x10000);
        supplementary += c >= 0x10000;
        surrogates += c >= 0xD800 && c <= 0xDFFF;
        const unsigned char category = class_of[c];
        if (category >= classes) {
            PyErr_SetString(PyExc_ValueError, "character class outside the requested range");
            return NULL;
        }
        characters[category]++;
    }

    const Py_ssize_t sizes[3] = {utf8_size, supplementary, surrogates};
    PyObject *result = PyTuple_New(3 + classes);
    if (result == NULL) return NULL;
    for (int i = 0; i < 3 + classes; i++) {
        PyObject *value = PyLong_FromSsize_t(i < 3 ? sizes[i] : characters[i - 3]);
        if (value == NULL) {
            Py_DECREF(result);
            return NULL;
        }
        PyTuple_SET_ITEM(result, i, value);
    }
    return result;
}

static PyMethodDef methods[] = {
    {"count_v1", count, METH_VARARGS, NULL},
    {"decode_v1", forgebench_json_decode, METH_O, NULL},
    {"encode_v1", forgebench_json_encode, METH_O, NULL},
    {"prepare_v1", forgebench_prepare, METH_VARARGS, NULL},
    {NULL, NULL, 0, NULL},
};

static int traverse(PyObject *module, visitproc visit, void *arg)
{
    PyObject **keys = PyModule_GetState(module);
    for (int i = 0; keys != NULL && i < KEY_SLOTS; i++) Py_VISIT(keys[i]);
    return 0;
}

static int clear(PyObject *module)
{
    PyObject **keys = PyModule_GetState(module);
    for (int i = 0; keys != NULL && i < KEY_SLOTS; i++) Py_CLEAR(keys[i]);
    return 0;
}

static void release(void *module) { clear(module); }

static PyModuleDef_Slot slots[] = {{0, NULL}};
static struct PyModuleDef module = {
    PyModuleDef_HEAD_INIT,
    .m_name = "forgebench_gateway_accel",
    .m_size = KEY_SLOTS * sizeof(PyObject *), /* zeroed by the interpreter */
    .m_methods = methods,
    .m_slots = slots,
    .m_traverse = traverse,
    .m_clear = clear,
    .m_free = release,
};

PyMODINIT_FUNC PyInit_forgebench_gateway_accel(void)
{
    return PyModuleDef_Init(&module);
}
