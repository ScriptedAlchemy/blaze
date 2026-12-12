//! Execute the exported C ABI in a fresh process under the host loader's deadline.
use core::ffi::{CStr, c_char, c_int, c_void};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;

const CHILD_IMAGE: &str = "BLAZE_TEST_CDYLIB_IMAGE";
const CHILD_CASE: &str = "BLAZE_TEST_CDYLIB_CASE";
const VERIFIED: i32 = 42;

pub(super) fn child_case() -> Option<String> {
    std::env::var_os(CHILD_IMAGE).map(|_| std::env::var(CHILD_CASE).expect("the library case to reconstruct"))
}

pub(super) fn run(bytes: &[u8], case: &str) {
    if let Some(path) = std::env::var_os(CHILD_IMAGE) {
        assert_eq!(std::env::var(CHILD_CASE).as_deref(), Ok(case));
        let path = Path::new(&path);
        assert!(std::fs::read(path).unwrap() == bytes, "{} differs from the test's export", path.display());
        verify(path, case);
        // A normal return from the dispatcher must never count as loader verification.
        std::process::exit(VERIFIED);
    }
    let extension = std::env::consts::DLL_EXTENSION;
    let status = crate::host::run(&format!("{case}.{extension}"), bytes, |path| {
        let mut child = Command::new(std::env::var_os("BLAZE_TEST_CHILD").expect("the suite's child entry"));
        child.env(CHILD_CASE, case).env(CHILD_IMAGE, path);
        child
    });
    assert_eq!(status.code(), Some(VERIFIED), "loading {case}: {status}");
}

// pthread_key_t is unsigned long on Darwin and unsigned int on glibc.
#[cfg(target_os = "macos")]
type ThreadKey = core::ffi::c_ulong;
#[cfg(target_os = "linux")]
type ThreadKey = core::ffi::c_uint;

#[cfg_attr(target_os = "linux", link(name = "dl"))]
unsafe extern "C" {
    fn dlopen(path: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn pthread_key_create(key: *mut ThreadKey, destructor: Option<unsafe extern "C" fn(*mut c_void)>) -> c_int;
    fn pthread_key_delete(key: ThreadKey) -> c_int;
    fn free(ptr: *mut c_void);
}

fn loader_error() -> String {
    // SAFETY: dlerror returns null or a thread-local C string valid until the next loader call.
    let why = unsafe { dlerror() };
    assert!(!why.is_null(), "the dynamic loader returned no diagnostic");
    unsafe { CStr::from_ptr(why) }.to_string_lossy().into_owned()
}

fn verify(path: &Path, case: &str) {
    let filename = CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut key: ThreadKey = 0;
    // SAFETY: key is writable and no destructor is installed. Reserving it before dlopen
    // distinguishes our key from the one the DSO initializer must acquire for itself.
    assert_eq!(unsafe { pthread_key_create(&raw mut key, None) }, 0);
    const RTLD_NOW: c_int = 2;
    // Linux RTLD_LOCAL is zero. No fixture requests RTLD_GLOBAL.
    // SAFETY: filename is NUL-terminated and names the image written by the parent test.
    let library = unsafe { dlopen(filename.as_ptr(), RTLD_NOW) };
    assert!(!library.is_null(), "dlopen {}: {}", path.display(), loader_error());
    let symbol = |name: &CStr| {
        // SAFETY: the library remains open and name is a C string for the duration of lookup.
        let address = unsafe { dlsym(library, name.as_ptr()) };
        assert!(!address.is_null(), "dlsym {name:?}: {}", loader_error());
        address
    };
    // SAFETY: these fixture exports take no arguments. answer returns a 32-bit integer and
    // each other named function returns a pointer. POSIX permits calling the dlsym address
    // with the symbol's exact function ABI while the image remains loaded.
    unsafe {
        if matches!(case, "rust_record" | "rust_data_tls") {
            let answer: unsafe extern "C" fn() -> u32 = core::mem::transmute(symbol(c"answer"));
            assert_eq!(answer(), 42);
        }
        let pointer = |name: &CStr| {
            let get: unsafe extern "C" fn() -> *mut c_void = core::mem::transmute(symbol(name));
            let value = get();
            assert!(!value.is_null(), "{name:?} returned null");
            value
        };
        match case {
            "rust_record" => {
                let identity = pointer(c"identity");
                // Darwin's __dso_handle names its Mach header. GNU's handle points to itself.
                #[cfg(target_os = "macos")]
                assert_eq!(identity.cast::<u32>().read(), 0xfeed_facf);
                #[cfg(target_os = "linux")]
                assert_eq!(identity.cast::<*mut c_void>().read(), identity);
            }
            "rust_data_tls" => {
                // descriptor() returns the initialized, two-word, aligned TLS descriptor.
                let [owned_key, offset] = pointer(c"descriptor").cast::<[u64; 2]>().read();
                assert_ne!(owned_key, u64::from(key));
                #[cfg(target_os = "macos")]
                {
                    assert_eq!(offset, owned_key.checked_mul(8).unwrap());
                    assert!(offset > 0);
                }
                #[cfg(target_os = "linux")]
                check_tls_root(library, pointer(c"thread_pointer").addr(), offset);

                // allocate() calls the host malloc(32), so the entire block is writable and
                // the matching host free may release it exactly once.
                let block = pointer(c"allocate");
                block.cast::<u8>().write_bytes(0x5a, 32);
                free(block);
            }
            #[cfg(target_os = "linux")]
            "linux_libm" => verify_libm(&symbol),
            "empty_library" => {}
            _ => panic!("unknown cdylib fixture {case}"),
        }
        // The pointers returned by this image are no longer used after dlclose.
        assert_eq!(dlclose(library), 0, "dlclose {}: {}", path.display(), loader_error());
        assert_eq!(pthread_key_delete(key), 0);
    }
}

/// SAFETY: lookup must resolve the standard libm functions in a live library.
#[cfg(target_os = "linux")]
unsafe fn verify_libm(lookup: &impl Fn(&CStr) -> *mut c_void) {
    // SAFETY: the library remains open during this call. Each address was checked for
    // null and is called with the standard C99 signature of the named math function.
    unsafe {
        let f_log2: extern "C" fn(f64) -> f64 = core::mem::transmute(lookup(c"log2"));
        let f_log2f: extern "C" fn(f32) -> f32 = core::mem::transmute(lookup(c"log2f"));
        let f_sin: extern "C" fn(f64) -> f64 = core::mem::transmute(lookup(c"sin"));
        let f_cos: extern "C" fn(f64) -> f64 = core::mem::transmute(lookup(c"cos"));
        let f_pow: extern "C" fn(f64, f64) -> f64 = core::mem::transmute(lookup(c"pow"));
        let f_exp: extern "C" fn(f64) -> f64 = core::mem::transmute(lookup(c"exp"));
        let f_fmod: extern "C" fn(f64, f64) -> f64 = core::mem::transmute(lookup(c"fmod"));
        let f_cbrt: extern "C" fn(f64) -> f64 = core::mem::transmute(lookup(c"cbrt"));
        let f_fma: extern "C" fn(f64, f64, f64) -> f64 = core::mem::transmute(lookup(c"fma"));
        let f_hypot: extern "C" fn(f64, f64) -> f64 = core::mem::transmute(lookup(c"hypot"));
        let f_atan2: extern "C" fn(f64, f64) -> f64 = core::mem::transmute(lookup(c"atan2"));
        assert_eq!(f_log2(8.0), 3.0);
        assert_eq!(f_log2f(8.0), 3.0);
        assert_eq!(f_sin(0.0), 0.0);
        assert_eq!(f_cos(0.0), 1.0);
        assert_eq!(f_pow(2.0, 10.0), 1024.0);
        assert_eq!(f_exp(0.0), 1.0);
        assert_eq!(f_fmod(7.5, 2.0), 1.5);
        assert_eq!(f_cbrt(8.0), 2.0);
        assert_eq!(f_fma(2.0, 3.0, 4.0), 10.0);
        assert_eq!(f_hypot(3.0, 4.0), 5.0);
        assert_eq!(f_atan2(0.0, 1.0), 0.0);
    }
}

#[cfg(target_os = "linux")]
fn check_tls_root(library: *mut c_void, thread_pointer: usize, offset: u64) {
    #[repr(C)]
    struct TlsIndex {
        module: usize,
        offset: usize,
    }
    unsafe extern "C" {
        fn dlinfo(handle: *mut c_void, request: c_int, info: *mut c_void) -> c_int;
        fn __tls_get_addr(index: *const TlsIndex) -> *mut c_void;
    }
    const RTLD_DI_TLS_MODID: c_int = 9;
    const OWNED: u64 = 1 << 63;
    assert_ne!(offset & OWNED, 0);
    let mut module = 0usize;
    // SAFETY: RTLD_DI_TLS_MODID writes one size_t for the open handle. This fixture has
    // no native TLS, so its Rust root starts at offset zero in that module's TLS block.
    assert_eq!(unsafe { dlinfo(library, RTLD_DI_TLS_MODID, (&raw mut module).cast()) }, 0);
    assert_ne!(module, 0);
    let index = TlsIndex { module, offset: 0 };
    let root = unsafe { __tls_get_addr(&raw const index) };
    assert!(!root.is_null());
    assert_eq!(thread_pointer.checked_add(usize::try_from(offset & !OWNED).unwrap()), Some(root.addr()));
}
