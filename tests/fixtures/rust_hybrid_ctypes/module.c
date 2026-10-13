#define PY_SSIZE_T_CLEAN
#include <Python.h>

void rust_entry(void (*callback)(void *), void *callback_arg);
void rust_leaf(int ready_fd);
void rust_spawn_hybrid_thread(
    void (*callback)(void *),
    void *callback_arg,
    void (*cleanup)(void *));
void rust_spawn_native_thread(int ready_fd);

static void call_python_callback(void *arg) {
    PyObject *callback = (PyObject *)arg;
    PyGILState_STATE gil_state = PyGILState_Ensure();
    PyObject *result = PyObject_CallNoArgs(callback);
    if (result == NULL) {
        PyErr_PrintEx(0);
    } else {
        Py_DECREF(result);
    }
    PyGILState_Release(gil_state);
}

static void decref_python_callback(void *arg) {
    PyObject *callback = (PyObject *)arg;
    PyGILState_STATE gil_state = PyGILState_Ensure();
    Py_DECREF(callback);
    PyGILState_Release(gil_state);
}

static int parse_callable(PyObject *arg, PyObject **callback_out) {
    if (!PyCallable_Check(arg)) {
        PyErr_SetString(PyExc_TypeError, "expected a Python callable");
        return 0;
    }

    *callback_out = arg;
    return 1;
}

static int parse_fd(PyObject *arg, int *fd_out) {
    long fd = PyLong_AsLong(arg);
    if (fd == -1 && PyErr_Occurred() != NULL) {
        return 0;
    }

    *fd_out = (int)fd;
    return 1;
}

static PyObject *py_rust_entry(PyObject *self, PyObject *arg) {
    PyObject *callback = NULL;
    (void)self;

    if (!parse_callable(arg, &callback)) {
        return NULL;
    }

    rust_entry(call_python_callback, callback);
    Py_RETURN_NONE;
}

static PyObject *py_rust_leaf(PyObject *self, PyObject *arg) {
    int ready_fd = 0;
    (void)self;

    if (!parse_fd(arg, &ready_fd)) {
        return NULL;
    }

    Py_BEGIN_ALLOW_THREADS
    rust_leaf(ready_fd);
    Py_END_ALLOW_THREADS
    Py_UNREACHABLE();
}

static PyObject *py_rust_spawn_hybrid_thread(PyObject *self, PyObject *arg) {
    PyObject *callback = NULL;
    (void)self;

    if (!parse_callable(arg, &callback)) {
        return NULL;
    }

    Py_INCREF(callback);
    rust_spawn_hybrid_thread(call_python_callback, callback, decref_python_callback);
    Py_RETURN_NONE;
}

static PyObject *py_rust_spawn_native_thread(PyObject *self, PyObject *arg) {
    int ready_fd = 0;
    (void)self;

    if (!parse_fd(arg, &ready_fd)) {
        return NULL;
    }

    rust_spawn_native_thread(ready_fd);
    Py_RETURN_NONE;
}

static PyMethodDef chronon_rust_hybrid_methods[] = {
    {"rust_entry", py_rust_entry, METH_O, NULL},
    {"rust_leaf", py_rust_leaf, METH_O, NULL},
    {"rust_spawn_hybrid_thread", py_rust_spawn_hybrid_thread, METH_O, NULL},
    {"rust_spawn_native_thread", py_rust_spawn_native_thread, METH_O, NULL},
    {NULL, NULL, 0, NULL},
};

static struct PyModuleDef chronon_rust_hybrid_module = {
    PyModuleDef_HEAD_INIT,
    "chronon_rust_hybrid_fixture",
    NULL,
    -1,
    chronon_rust_hybrid_methods,
    NULL,
    NULL,
    NULL,
    NULL,
};

PyMODINIT_FUNC PyInit_chronon_rust_hybrid_fixture(void) {
    return PyModule_Create(&chronon_rust_hybrid_module);
}
