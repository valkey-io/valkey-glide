// Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

//! Resolves libfabric at run time instead of at process load.
//!
//! # Why this module exists
//!
//! The libfabric bindings normally ask the linker to record a hard dependency on
//! `libfabric`. The operating system resolves that dependency while it is opening
//! the executable, before any of this program's code runs, so a machine without
//! libfabric installed cannot start the process at all — even if the program was
//! never going to use a fabric. That makes RDMA impossible to ship switched off
//! because the cost lands on every user rather than the ones who opted in.
//!
//! This module removes that dependency. It defines the small number of libfabric
//! entry points that are real linker symbols, and each one looks the real
//! function up the first time it is called. The program now starts anywhere.
//! A missing libfabric becomes an ordinary error at the point someone asks for a
//! fabric, which callers can catch and fall back from.
//!
//! # Why the list is short
//!
//! Almost all of libfabric's API is declared `static inline` in its headers, and
//! those calls reach the provider through function-pointer tables hanging off the
//! objects that `fi_getinfo` and `fi_fabric` hand back. They are compiled
//! directly into this build and are not linker symbols at all. Only the handful
//! below have to be found by name — the ones needed to bootstrap, before any
//! object exists to carry a table.
//!
//! # The trade this makes
//!
//! Resolving by name at run time means the libfabric that gets loaded is not
//! necessarily the one these bindings were generated against. Everything past
//! the bootstrap reads struct fields at fixed offsets, and nothing checks that
//! those offsets still agree. [`ensure_loaded`] therefore refuses any libfabric
//! older than the headers this crate was built from or of a different major
//! version.

use crate::error::RdmaError;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Where to look for libfabric, in order.
///
/// The EFA installer puts its copy outside the default search path, so name it
/// explicitly rather than requiring every deployment to set `LD_LIBRARY_PATH`.
/// The bare name is last so that a normal system install still wins for anyone
/// who has one.
#[cfg(target_os = "linux")]
const SEARCH_PATHS: &[&str] = &[
    // EFA ships its own libfabric, built against the same driver, and installs it
    // outside the loader's usual reach. It goes first because on a machine that
    // has one, it is the copy that can actually talk to the hardware.
    "/opt/amazon/efa/lib64/libfabric.so.1",
    "/opt/amazon/efa/lib/libfabric.so.1",
    // Then whatever the loader would find on its own, which is how an operator
    // points at a particular copy without editing anything here.
    "libfabric.so.1",
    // Then the usual home for a locally built one. Worth naming explicitly:
    // common distributions still package libfabric 1.x, so anyone who needs the
    // 2.x this crate is built against has probably built it themselves, and a
    // fresh `make install` is not visible by name until `ldconfig` has run.
    "/usr/local/lib64/libfabric.so.1",
    "/usr/local/lib/libfabric.so.1",
    // Last, the unversioned name, which usually only exists where development
    // headers are installed.
    "libfabric.so",
];

#[cfg(target_os = "macos")]
const SEARCH_PATHS: &[&str] = &[
    "libfabric.1.dylib",
    "libfabric.dylib",
    "/opt/homebrew/opt/libfabric/lib/libfabric.1.dylib",
    "/usr/local/opt/libfabric/lib/libfabric.1.dylib",
];

/// Overrides [`SEARCH_PATHS`] entirely when set, for operators who keep
/// libfabric somewhere unusual.
const PATH_OVERRIDE_VAR: &str = "GLIDE_LIBFABRIC_PATH";

/// The libfabric API version these bindings were generated against.
///
/// libfabric encodes a version as major in the high 16 bits, minor in the low 16.
/// A library reporting an older version or a different major version may lay
/// its structs out differently from what this build expects, so it is refused.
const HEADER_API_VERSION: u32 = (glide_libfabric_sys::bindgen::FI_MAJOR_VERSION << 16)
    | glide_libfabric_sys::bindgen::FI_MINOR_VERSION;

/// The libfabric entry points that are real linker symbols.
///
/// Every other `fi_*` call this crate makes is `static inline` in libfabric's
/// headers and is compiled into this build directly.
/// Named positions into [`SYMBOLS`] and the resolved table beside it.
///
/// Spelled out rather than written as bare numbers at each call site, because
/// the two arrays are matched up by position and nothing else. Getting a number
/// wrong would bind a call to a different libfabric function of a different
/// shape, which no compiler or linker can catch. `names_and_positions_agree`
/// checks every one of these against the name it is supposed to point at.
mod slot {
    pub const GETINFO: usize = 0;
    pub const FREEINFO: usize = 1;
    pub const DUPINFO: usize = 2;
    pub const FABRIC: usize = 3;
    pub const STRERROR: usize = 4;
    pub const VERSION: usize = 5;
    pub const OPEN: usize = 6;
    pub const PARAM_GET: usize = 7;
}

const SYMBOLS: [&CStr; 8] = [
    c"fi_getinfo",
    c"fi_freeinfo",
    c"fi_dupinfo",
    c"fi_fabric",
    c"fi_strerror",
    c"fi_version",
    c"fi_open",
    c"fi_param_get",
];

/// The resolved addresses, in the order of [`SYMBOLS`].
///
/// Raw function pointers, so the concrete signature is applied at each call site
/// rather than here.
struct Resolved {
    address: [*mut c_void; SYMBOLS.len()],
}

// Safe because the contents are immutable once built, and dlopen handles stay
// valid for the life of the process — this module never calls dlclose.
unsafe impl Send for Resolved {}
unsafe impl Sync for Resolved {}

/// Why libfabric could not be made available.
struct LoadFailure {
    /// Every candidate tried, with the loader's complaint about each.
    attempts: Vec<String>,
}

static LIBFABRIC: OnceLock<Result<Resolved, LoadFailure>> = OnceLock::new();
static INITIALIZING_EPOCH: AtomicU64 = AtomicU64::new(0);

fn load_result(
    init: impl FnOnce() -> Result<Resolved, LoadFailure>,
) -> Option<&'static Result<Resolved, LoadFailure>> {
    if let Some(result) = LIBFABRIC.get() {
        return Some(result);
    }
    let epoch = crate::fabric::process_epoch();
    // Publish the owner before OnceLock can enter its initializing state.
    if INITIALIZING_EPOCH
        .compare_exchange(0, epoch, Ordering::AcqRel, Ordering::Acquire)
        .is_err_and(|owner| owner != epoch)
    {
        return None;
    }
    Some(LIBFABRIC.get_or_init(init))
}

/// The loader's description of the most recent failure, if it left one.
fn last_error() -> String {
    // SAFETY: dlerror returns either null or a pointer to a C string owned by
    // the loader, valid until the next call on this thread.
    let message = unsafe { libc::dlerror() };
    if message.is_null() {
        "no error reported".to_string()
    } else {
        unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Opens one candidate and resolves every symbol in it.
///
/// Resolves all of them or none: a library that supplies only part of the list
/// is a worse outcome than no library at all, because the gap would not show up
/// until the call that needed it.
fn try_candidate(path: &str) -> Result<Resolved, String> {
    let c_path = std::ffi::CString::new(path).map_err(|_| format!("{path}: not a valid path"))?;

    // Clear any stale message so last_error() describes this attempt.
    unsafe { libc::dlerror() };

    // RTLD_LAZY is enough: the symbols below are looked up explicitly, and
    // binding the rest lazily keeps the open cheap. RTLD_LOCAL keeps libfabric's
    // symbols out of the global namespace, so nothing else in the process can
    // accidentally bind to them.
    let handle = unsafe { libc::dlopen(c_path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return Err(format!("{path}: {}", last_error()));
    }

    let mut address = [std::ptr::null_mut(); SYMBOLS.len()];
    for (slot, name) in address.iter_mut().zip(SYMBOLS) {
        unsafe { libc::dlerror() };
        let symbol = unsafe { libc::dlsym(handle, name.as_ptr()) };
        if symbol.is_null() {
            let complaint = last_error();
            unsafe { libc::dlclose(handle) };
            return Err(format!(
                "{path}: loaded, but {} is missing: {complaint}",
                name.to_string_lossy()
            ));
        }
        *slot = symbol;
    }

    // SAFETY: this slot holds fi_version, resolved above, and it takes no arguments.
    let runtime_version = unsafe {
        std::mem::transmute::<*mut c_void, extern "C" fn() -> u32>(address[slot::VERSION])()
    };
    if let Some(complaint) = version_complaint(runtime_version) {
        unsafe { libc::dlclose(handle) };
        return Err(format!("{path}: {complaint}"));
    }

    // The handle is deliberately not closed and not stored. The resolved
    // addresses have to stay valid for the life of the process.
    Ok(Resolved { address })
}

/// Walks the candidate list once, keeping the first library that supplies
/// everything.
fn load() -> Result<Resolved, LoadFailure> {
    let override_path = std::env::var(PATH_OVERRIDE_VAR).ok();
    let candidates: Vec<&str> = match override_path.as_deref() {
        Some(path) => vec![path],
        None => SEARCH_PATHS.to_vec(),
    };

    let mut attempts = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        match try_candidate(candidate) {
            Ok(resolved) => return Ok(resolved),
            Err(complaint) => attempts.push(complaint),
        }
    }
    Err(LoadFailure { attempts })
}

/// The resolved symbol table, or nothing if libfabric could not be loaded.
fn resolved() -> Option<&'static Resolved> {
    load_result(load)?.as_ref().ok()
}

/// Loads libfabric and checks that it is new enough to match these bindings.
///
/// Call this before setting up a fabric, so that a host without libfabric
/// reports it as an ordinary error rather than by crashing somewhere further in.
/// Repeat calls are cheap; the work happens once. A child forked before the
/// parent's load completes receives an error instead of waiting for a thread
/// that does not exist in the child. A completed result is reused after a fork.
///
/// # Errors
///
/// Returns [`RdmaError::LibfabricUnavailable`] if no candidate could be loaded
/// at a compatible version, naming each one tried and why it was passed over,
/// or if the parent had not finished loading when this process forked.
pub fn ensure_loaded() -> Result<(), RdmaError> {
    match load_result(load) {
        Some(Ok(_)) => Ok(()),
        Some(Err(failure)) => Err(RdmaError::LibfabricUnavailable {
            detail: failure.attempts.join("; "),
        }),
        None => Err(RdmaError::LibfabricUnavailable {
            detail: "libfabric initialization was in progress when this process forked; \
                     call ensure_loaded() before forking or exec a new process"
                .into(),
        }),
    }
}

/// Why a libfabric reporting `runtime_version` cannot be used, or `None` if it
/// can.
///
/// An older minor version may be missing fields the headers have, and a
/// different major version may have moved them, so either may lay its structs
/// out differently from what these bindings read. libfabric's own check in
/// `fi_getinfo` only covers a request newer than the library, so both are
/// checked here.
fn version_complaint(runtime_version: u32) -> Option<String> {
    (runtime_version >> 16 != HEADER_API_VERSION >> 16 || runtime_version < HEADER_API_VERSION)
        .then(|| {
            format!(
                "libfabric reports API {}.{}, but this build needs {}.{} or a later {}.x; \
                 the two may disagree about how libfabric's structures are laid out",
                runtime_version >> 16,
                runtime_version & 0xffff,
                HEADER_API_VERSION >> 16,
                HEADER_API_VERSION & 0xffff,
                HEADER_API_VERSION >> 16,
            )
        })
}

/// The libfabric API version this crate's bindings were generated against.
///
/// This is what should be handed to `fi_getinfo`: it states which layout the
/// caller was compiled for, so libfabric can present its structures that way.
/// Asking the loaded library for its own version instead tells it nothing and
/// gives up the compatibility check it offers.
pub const fn header_api_version() -> u32 {
    HEADER_API_VERSION
}

/// Looks up a slot, or returns `$fallback` if libfabric never loaded.
///
/// The fallback only matters to a caller that skipped [`ensure_loaded`]; it
/// keeps that mistake a returned failure rather than a crash.
macro_rules! forward {
    ($index:expr, $signature:ty, $fallback:expr) => {
        match resolved() {
            // SAFETY: the index names a symbol resolved out of libfabric, and
            // the signature matches its declaration in libfabric's headers.
            Some(table) => unsafe {
                std::mem::transmute::<*mut c_void, $signature>(table.address[$index])
            },
            None => return $fallback,
        }
    };
}

/// libfabric's code for "no data available", returned when no provider matches.
/// Reused here for "there was no libfabric at all", which is as true.
///
/// libfabric defines this as the platform's own `ENODATA`, and that number is
/// not the same everywhere: 61 on Linux, 96 on macOS. Taking it from `libc`
/// keeps it correct for whatever target is being built.
const FI_ENODATA: c_int = libc::ENODATA;

// The definitions below take the place of libfabric's own exported symbols.
// Both this crate's generated bindings and the compiled static-inline wrappers
// resolve their libfabric references against these.
//
// Each is named after the function it stands in for but with a `glide_` prefix.
// A library built from this crate exports these names, and a process may also load
// the real libfabric. Under libfabric's own names, the dynamic loader could then
// bind this crate's calls to the real functions, skipping `ensure_loaded`'s
// version check, or bind the other library's calls to these, which fail until
// this crate has loaded libfabric. `glide-libfabric-sys` links to the same
// prefixed names.

/// See `fi_getinfo(3)`.
///
/// # Safety
///
/// The caller upholds libfabric's contract for this function.
#[unsafe(no_mangle)]
unsafe extern "C" fn glide_fi_getinfo(
    version: u32,
    node: *const c_char,
    service: *const c_char,
    flags: u64,
    hints: *const c_void,
    info: *mut *mut c_void,
) -> c_int {
    let real = forward!(
        slot::GETINFO,
        unsafe extern "C" fn(
            u32,
            *const c_char,
            *const c_char,
            u64,
            *const c_void,
            *mut *mut c_void,
        ) -> c_int,
        -FI_ENODATA
    );
    unsafe { real(version, node, service, flags, hints, info) }
}

/// See `fi_freeinfo(3)`.
///
/// # Safety
///
/// The caller upholds libfabric's contract for this function.
#[unsafe(no_mangle)]
unsafe extern "C" fn glide_fi_freeinfo(info: *mut c_void) {
    // Spelled out rather than going through `forward!`, because this is the one
    // shim that returns nothing and so has no fallback value to hand back.
    let Some(table) = resolved() else {
        // Nothing was ever allocated by a libfabric that does not exist, so
        // there is nothing to free.
        return;
    };
    // SAFETY: this slot holds fi_freeinfo, and the signature matches its declaration
    // in libfabric's headers.
    let real = unsafe {
        std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void)>(
            table.address[slot::FREEINFO],
        )
    };
    unsafe { real(info) }
}

/// See `fi_dupinfo(3)`.
///
/// # Safety
///
/// The caller upholds libfabric's contract for this function.
#[unsafe(no_mangle)]
unsafe extern "C" fn glide_fi_dupinfo(info: *const c_void) -> *mut c_void {
    let real = forward!(
        slot::DUPINFO,
        unsafe extern "C" fn(*const c_void) -> *mut c_void,
        std::ptr::null_mut()
    );
    unsafe { real(info) }
}

/// See `fi_fabric(3)`.
///
/// # Safety
///
/// The caller upholds libfabric's contract for this function.
#[unsafe(no_mangle)]
unsafe extern "C" fn glide_fi_fabric(
    attr: *mut c_void,
    fabric: *mut *mut c_void,
    context: *mut c_void,
) -> c_int {
    let real = forward!(
        slot::FABRIC,
        unsafe extern "C" fn(*mut c_void, *mut *mut c_void, *mut c_void) -> c_int,
        -FI_ENODATA
    );
    unsafe { real(attr, fabric, context) }
}

/// See `fi_strerror(3)`.
///
/// # Safety
///
/// The caller upholds libfabric's contract for this function.
#[unsafe(no_mangle)]
unsafe extern "C" fn glide_fi_strerror(errnum: c_int) -> *const c_char {
    let real = forward!(
        slot::STRERROR,
        unsafe extern "C" fn(c_int) -> *const c_char,
        c"libfabric is not loaded".as_ptr()
    );
    unsafe { real(errnum) }
}

/// See `fi_version(3)`.
///
/// Reports the version of the libfabric that actually loaded, which is not
/// necessarily the one these bindings were built against — see
/// [`header_api_version`].
#[unsafe(no_mangle)]
extern "C" fn glide_fi_version() -> u32 {
    let real = forward!(slot::VERSION, extern "C" fn() -> u32, 0);
    real()
}

/// See `fi_open(3)`.
///
/// # Safety
///
/// The caller upholds libfabric's contract for this function.
#[unsafe(no_mangle)]
unsafe extern "C" fn glide_fi_open(
    version: u32,
    name: *const c_char,
    attr: *mut c_void,
    attr_len: usize,
    flags: u64,
    fid: *mut *mut c_void,
    context: *mut c_void,
) -> c_int {
    let real = forward!(
        slot::OPEN,
        unsafe extern "C" fn(
            u32,
            *const c_char,
            *mut c_void,
            usize,
            u64,
            *mut *mut c_void,
            *mut c_void,
        ) -> c_int,
        -FI_ENODATA
    );
    unsafe { real(version, name, attr, attr_len, flags, fid, context) }
}

/// See `fi_param_get(3)`.
///
/// # Safety
///
/// The caller upholds libfabric's contract for this function.
#[unsafe(no_mangle)]
unsafe extern "C" fn glide_fi_param_get(
    provider: *mut c_void,
    param_name: *const c_char,
    value: *mut c_void,
) -> c_int {
    let real = forward!(
        slot::PARAM_GET,
        unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> c_int,
        -FI_ENODATA
    );
    unsafe { real(provider, param_name, value) }
}

#[cfg(test)]
mod tests {
    use super::{
        FI_ENODATA, HEADER_API_VERSION, SYMBOLS, ensure_loaded, header_api_version,
        version_complaint,
    };

    #[cfg(unix)]
    #[test]
    fn an_incomplete_parent_load_fails_in_the_child() {
        const ALONE: &str = "GLIDE_RDMA_LOADER_FORK_TEST";
        if std::env::var_os(ALONE).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "libfabric_dl::tests::an_incomplete_parent_load_fails_in_the_child",
                    "--test-threads=1",
                ])
                .env(ALONE, "1")
                .output()
                .expect("runs alone with a fresh loader");
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            return;
        }

        fn child_reports(expected: &str) -> bool {
            // SAFETY: the child only checks the loader, then exits without unwinding.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");
            if pid == 0 {
                unsafe { libc::alarm(2) };
                let correct = matches!(
                    super::ensure_loaded(),
                    Err(super::RdmaError::LibfabricUnavailable { detail })
                        if detail.contains(expected)
                ) && super::glide_fi_version() == 0;
                unsafe { libc::_exit(if correct { 0 } else { 1 }) };
            }
            let mut status = 0;
            assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
            libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
        }

        assert!(super::LIBFABRIC.get().is_none());
        let entered = std::sync::Arc::new(std::sync::Barrier::new(2));
        let release = std::sync::Arc::new(std::sync::Barrier::new(2));
        let loader = std::thread::spawn({
            let (entered, release) = (entered.clone(), release.clone());
            move || {
                super::load_result(|| {
                    entered.wait();
                    release.wait();
                    Err(super::LoadFailure {
                        attempts: vec!["completed parent load".into()],
                    })
                });
            }
        });
        entered.wait();
        let rejected = child_reports("initialization was in progress");
        let concurrent = std::thread::spawn(|| {
            super::load_result(|| panic!("the first load must be reused"));
        });
        release.wait();
        loader.join().unwrap();
        concurrent.join().unwrap();
        assert!(rejected, "the child returns an error without waiting");
        assert!(child_reports("completed parent load"));
    }

    #[test]
    fn names_and_positions_agree() {
        // The shims reach their function by position, so a reordered SYMBOLS
        // list would silently point every call at the wrong function. Nothing
        // else would notice: the names are strings and the addresses are
        // untyped.
        for (position, expected) in [
            (super::slot::GETINFO, "fi_getinfo"),
            (super::slot::FREEINFO, "fi_freeinfo"),
            (super::slot::DUPINFO, "fi_dupinfo"),
            (super::slot::FABRIC, "fi_fabric"),
            (super::slot::STRERROR, "fi_strerror"),
            (super::slot::VERSION, "fi_version"),
            (super::slot::OPEN, "fi_open"),
            (super::slot::PARAM_GET, "fi_param_get"),
        ] {
            assert_eq!(
                SYMBOLS[position].to_str().unwrap(),
                expected,
                "position {position} should name {expected}"
            );
        }
    }

    #[test]
    fn the_wrappers_and_bindings_call_the_renamed_stand_ins() {
        // glide-libfabric-sys is a separate crate, so the glide-rdma package
        // published to crates.io doesn't include it. Read its files at run
        // time, and skip the check when they aren't there.
        let sys = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("glide-libfabric-sys");
        if !sys.is_dir() {
            eprintln!("skipped: {} not found", sys.display());
            return;
        }
        let read = |file: &str| {
            std::fs::read_to_string(sys.join(file)).unwrap_or_else(|err| {
                panic!("glide-libfabric-sys/{file} should be readable: {err}")
            })
        };

        let wrapper = read("wrapper.c");
        let bindings = read("src/bindings.rs");

        for name in SYMBOLS {
            let name = name.to_str().unwrap();
            let rename = format!("#define {name}(...) glide_{name}(__VA_ARGS__)");
            assert!(
                wrapper.contains(&rename),
                "wrapper.c should have `{rename}`"
            );
            let declared = format!("pub fn {name}(");
            let at = bindings
                .find(&declared)
                .unwrap_or_else(|| panic!("bindings.rs should declare {name}"));
            let block = &bindings[bindings[..at].rfind("extern \"C\"").unwrap()..at];
            assert!(
                block.contains(&format!("glide_{name}\"]")),
                "bindings.rs should link {name} to glide_{name}"
            );
        }
    }

    #[test]
    fn header_api_version_is_set() {
        // The bindings are the only source of this number. If a regeneration
        // dropped the version constants, it would be 0 and ensure_loaded would
        // accept any libfabric at all. libfabric has been on 2.x since before
        // this crate existed.
        assert!(header_api_version() >> 16 >= 2, "major version looks unset");
    }

    #[test]
    fn the_shims_stand_in_for_the_real_symbols() {
        ensure_loaded().expect("libfabric should load");
        // fi_strerror goes out through the shim and comes back with libfabric's
        // own wording, which is only possible if the forwarding works.
        // SAFETY: fi_strerror takes an error number and returns a static string.
        let message = unsafe { std::ffi::CStr::from_ptr(super::glide_fi_strerror(0)) };
        assert_ne!(
            message.to_string_lossy(),
            "libfabric is not loaded",
            "fi_strerror returned the not-loaded placeholder"
        );
    }

    #[test]
    fn the_not_loaded_code_belongs_to_the_target() {
        // The shims report a missing libfabric as -FI_ENODATA, and libfabric
        // defines that as the platform's own ENODATA: 61 on Linux, 96 on macOS.
        // The generated bindings cannot supply it, because they carry whichever
        // number belonged to the machine that ran bindgen. Writing the number
        // out here would make the error code wrong on every other platform.
        let expected = if cfg!(target_os = "linux") { 61 } else { 96 };
        assert_eq!(
            FI_ENODATA, expected,
            "ENODATA is not the value this target uses"
        );
    }

    fn version(major: u32, minor: u32) -> u32 {
        (major << 16) | minor
    }

    #[test]
    fn the_same_or_a_later_minor_version_is_accepted() {
        let major = HEADER_API_VERSION >> 16;
        let minor = HEADER_API_VERSION & 0xffff;
        assert_eq!(version_complaint(HEADER_API_VERSION), None);
        assert_eq!(version_complaint(version(major, minor + 1)), None);
        assert_eq!(version_complaint(version(major, 0xffff)), None);
    }

    #[test]
    fn an_older_or_a_different_major_version_is_refused() {
        let major = HEADER_API_VERSION >> 16;
        let minor = HEADER_API_VERSION & 0xffff;
        let mut refused = vec![version(major - 1, 0xffff), version(major + 1, 0)];
        if minor > 0 {
            refused.push(version(major, minor - 1));
        }
        for runtime in refused {
            assert!(
                version_complaint(runtime).is_some(),
                "{}.{} should be refused",
                runtime >> 16,
                runtime & 0xffff
            );
        }
    }
}
