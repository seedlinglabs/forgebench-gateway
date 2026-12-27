#define KEY_SLOTS 1024 /* recent short member names, kept as module state */

PyObject *forgebench_json_decode(PyObject *module, PyObject *raw);
PyObject *forgebench_json_encode(PyObject *module, PyObject *value);
PyObject *forgebench_prepare(PyObject *module, PyObject *args);
