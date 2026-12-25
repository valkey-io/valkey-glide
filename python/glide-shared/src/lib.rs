use pyo3::ffi;
use pyo3::prelude::*;
use std::os::raw::c_char;

type PyObject = Py<PyAny>;

/// CommandResponse layout — must match ffi/src/lib.rs `CommandResponse` exactly.
/// If you change this struct, you must also update the corresponding struct in ffi/src/lib.rs
/// and the CFFI declarations in python/glide-shared/glide_shared/_glide_ffi.py.
#[repr(C)]
struct CommandResponse {
    response_type: i32,
    _pad0: i32,
    int_value: i64,
    float_value: f64,
    bool_value: bool,
    _pad1: [u8; 7],
    string_value: *const c_char,
    string_value_len: i64,
    array_value: *const CommandResponse,
    array_value_len: i64,
    map_key: *const CommandResponse,
    map_value: *const CommandResponse,
    sets_value: *const CommandResponse,
    sets_value_len: i64,
    arena_ptr: *mut std::ffi::c_void,
}

/// Cached reference to an attribute of glide_shared.exceptions.
/// Wrapped for Send+Sync safety — the pointer is valid for the process lifetime.
struct PyClassPtr(*mut ffi::PyObject);
unsafe impl Sync for PyClassPtr {}
unsafe impl Send for PyClassPtr {}

static GET_REQUEST_ERROR_CLASS: std::sync::OnceLock<PyClassPtr> = std::sync::OnceLock::new();

/// The class of each `RequestErrorType` code below this is looked up once. It is above every code
/// glide-core sends, so a new code needs no change here.
const CACHED_ERROR_TYPES: usize = 16;
static ERROR_CLASS_BY_TYPE: [std::sync::OnceLock<PyClassPtr>; CACHED_ERROR_TYPES] =
    [const { std::sync::OnceLock::new() }; CACHED_ERROR_TYPES];

/// The exception class for glide-core's `RequestErrorType` `error_type` (an error node's
/// `int_value`), from `glide_shared.exceptions.get_request_error_class`, the mapping top-level
/// errors use. A known code's class is cached, which saves a Python call for each nested
/// error. Returns a new reference, or null with no Python error set.
unsafe fn request_error_class(error_type: i64) -> *mut ffi::PyObject {
    unsafe {
        let Some(cache) = usize::try_from(error_type)
            .ok()
            .and_then(|index| ERROR_CLASS_BY_TYPE.get(index))
        else {
            return lookup_request_error_class(error_type);
        };
        if let Some(cached) = cache.get() {
            ffi::Py_INCREF(cached.0);
            return cached.0;
        }
        // Not `get_or_init`: the lookup runs Python code, which can let another thread take
        // the GIL and then wait on this cache while holding it. A failed lookup is not cached.
        let cls = lookup_request_error_class(error_type);
        if !cls.is_null() && cache.set(PyClassPtr(cls)).is_ok() {
            // The cache keeps its own reference for the life of the process.
            ffi::Py_INCREF(cls);
        }
        cls
    }
}

/// Calls `get_request_error_class(error_type)`. Returns a new reference, or null with no Python
/// error set.
unsafe fn lookup_request_error_class(error_type: i64) -> *mut ffi::PyObject {
    unsafe {
        let lookup = get_exceptions_attr(&GET_REQUEST_ERROR_CLASS, c"get_request_error_class");
        if lookup.is_null() {
            return std::ptr::null_mut();
        }
        let cls = ffi::PyObject_CallFunction(lookup, c"L".as_ptr(), error_type);
        if cls.is_null() {
            ffi::PyErr_Clear();
        }
        cls
    }
}

/// Get (and cache in `cache`) the attribute `name` of glide_shared.exceptions.
unsafe fn get_exceptions_attr(
    cache: &std::sync::OnceLock<PyClassPtr>,
    name: &std::ffi::CStr,
) -> *mut ffi::PyObject {
    cache
        .get_or_init(|| unsafe {
            let mod_name =
                ffi::PyUnicode_FromStringAndSize(c"glide_shared.exceptions".as_ptr(), 23);
            if mod_name.is_null() {
                ffi::PyErr_Clear();
                return PyClassPtr(std::ptr::null_mut());
            }
            let module = ffi::PyImport_Import(mod_name);
            ffi::Py_DECREF(mod_name);
            if module.is_null() {
                ffi::PyErr_Clear();
                return PyClassPtr(std::ptr::null_mut());
            }
            let cls = ffi::PyObject_GetAttrString(module, name.as_ptr());
            ffi::Py_DECREF(module);
            if cls.is_null() {
                ffi::PyErr_Clear();
                return PyClassPtr(std::ptr::null_mut());
            }
            PyClassPtr(cls)
        })
        .0
}

/// Response type values — must match ffi/src/lib.rs `ResponseType` enum exactly.
/// If you add or change variants, you must also update the ResponseType enum in ffi/src/lib.rs
/// and the CFFI declarations in python/glide-shared/glide_shared/_glide_ffi.py.
unsafe fn convert(resp: *const CommandResponse) -> *mut ffi::PyObject {
    if resp.is_null() {
        return unsafe {
            {
                let n = ffi::Py_None();
                ffi::Py_INCREF(n);
                n
            }
        };
    }
    let r = unsafe { &*resp };
    match r.response_type {
        0 => unsafe {
            {
                let n = ffi::Py_None();
                ffi::Py_INCREF(n);
                n
            }
        },
        1 => unsafe { ffi::PyLong_FromLongLong(r.int_value) },
        2 => unsafe { ffi::PyFloat_FromDouble(r.float_value) },
        3 => unsafe { ffi::PyBool_FromLong(r.bool_value as std::ffi::c_long) },
        4 => unsafe { ffi::PyBytes_FromStringAndSize(r.string_value, r.string_value_len as isize) },
        5 => unsafe {
            let len = r.array_value_len as isize;
            let list = ffi::PyList_New(len);
            if list.is_null() {
                return std::ptr::null_mut();
            }
            for i in 0..len {
                let item = convert(r.array_value.offset(i));
                if item.is_null() {
                    ffi::Py_DECREF(list);
                    return std::ptr::null_mut();
                }
                ffi::PyList_SetItem(list, i, item);
            }
            list
        },
        6 => unsafe {
            // Map — wrapper layout: array_value[i].map_key / .map_value
            let n = r.array_value_len as isize;
            let dict = ffi::PyDict_New();
            if dict.is_null() {
                return std::ptr::null_mut();
            }
            for i in 0..n {
                let wrapper = &*r.array_value.offset(i);
                let key = convert(wrapper.map_key);
                if key.is_null() {
                    ffi::Py_DECREF(dict);
                    return std::ptr::null_mut();
                }
                let val = convert(wrapper.map_value);
                if val.is_null() {
                    ffi::Py_DECREF(key);
                    ffi::Py_DECREF(dict);
                    return std::ptr::null_mut();
                }
                ffi::PyDict_SetItem(dict, key, val);
                ffi::Py_DECREF(key);
                ffi::Py_DECREF(val);
            }
            dict
        },
        7 => unsafe {
            let len = r.sets_value_len as isize;
            let set = ffi::PySet_New(std::ptr::null_mut());
            if set.is_null() {
                return std::ptr::null_mut();
            }
            for i in 0..len {
                let item = convert(r.sets_value.offset(i));
                if item.is_null() {
                    ffi::Py_DECREF(set);
                    return std::ptr::null_mut();
                }
                ffi::PySet_Add(set, item);
                ffi::Py_DECREF(item);
            }
            set
        },
        8 => unsafe {
            let s = ffi::PyUnicode_FromStringAndSize(c"OK".as_ptr(), 2);
            if !s.is_null() {
                // Intern so that `result is OK` identity checks pass
                let mut interned = s;
                ffi::PyUnicode_InternInPlace(&mut interned);
                interned
            } else {
                s
            }
        },
        9 => unsafe {
            // Error response: an instance of the class its error type maps to, such as
            // TimeoutError(message) or ConnectionError(message), else RequestError(message)
            let cls = request_error_class(r.int_value);
            if cls.is_null() {
                // Fallback: return raw bytes if class not found
                return ffi::PyBytes_FromStringAndSize(r.string_value, r.string_value_len as isize);
            }
            let msg = ffi::PyUnicode_FromStringAndSize(r.string_value, r.string_value_len as isize);
            if msg.is_null() {
                ffi::Py_DECREF(cls);
                ffi::PyErr_Clear();
                return {
                    let n = ffi::Py_None();
                    ffi::Py_INCREF(n);
                    n
                };
            }
            let args = ffi::PyTuple_New(1);
            if args.is_null() {
                ffi::Py_DECREF(msg);
                ffi::Py_DECREF(cls);
                ffi::PyErr_Clear();
                return {
                    let n = ffi::Py_None();
                    ffi::Py_INCREF(n);
                    n
                };
            }
            ffi::PyTuple_SetItem(args, 0, msg); // steals ref to msg
            let obj = ffi::PyObject_CallObject(cls, args);
            ffi::Py_DECREF(args);
            ffi::Py_DECREF(cls);
            if obj.is_null() {
                ffi::PyErr_Clear();
                return {
                    let n = ffi::Py_None();
                    ffi::Py_INCREF(n);
                    n
                };
            }
            obj
        },
        _ => unsafe {
            {
                let n = ffi::Py_None();
                ffi::Py_INCREF(n);
                n
            }
        },
    }
}

/// Parse a CommandResponse and return (result, arena_ptr).
/// The caller must call free_response_arena(arena_ptr) when done.
#[pyfunction]
fn parse_response(py: Python<'_>, ptr: usize) -> (PyObject, usize) {
    if ptr == 0 {
        return (py.None(), 0);
    }
    let resp = ptr as *const CommandResponse;
    let arena_ptr = unsafe { (*resp).arena_ptr as usize };
    let raw = unsafe { convert(resp) };
    let obj = if raw.is_null() {
        py.None()
    } else {
        unsafe { Bound::from_owned_ptr(py, raw).unbind() }
    };
    (obj, arena_ptr)
}

#[pymodule(gil_used = false)]
fn _fast_response(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(parse_response, m)?)?;
    Ok(())
}
