//! No floating point in the C library's printf and scanf. ESP-IDF's table of libc functions for
//! the ROM (newlib_init.c) names `_printf_float` and `_scanf_float` whenever the nano formats
//! are on, which alone links their code and newlib's decimal conversion (dtoa, strtod and their
//! big numbers, 14.6 KB) into the image. No format text of the image has a floating-point
//! conversion: the firmware formats its floats in Rust (`vdm_esp_core::common`). These two take
//! their place, so the library members that define them are not linked.

use core::ffi::{c_int, c_void};

/// What nano printf calls for `%e`, `%f`, `%g` and `%a`: an output error, the call prints nothing
/// more. (Skipping the conversion would leave its argument in the list and shift every later one.)
#[no_mangle]
pub extern "C" fn _printf_float(
    _reent: *mut c_void,
    _data: *mut c_void,
    _file: *mut c_void,
    _put: *mut c_void,
    _args: *mut c_void,
) -> c_int {
    -1
}

/// What nano scanf calls for a floating-point conversion: a matching failure
/// (`MATCH_FAILURE` of nano-vfscanf_local.h), the scan ends with what it has assigned.
#[no_mangle]
pub extern "C" fn _scanf_float(
    _reent: *mut c_void,
    _data: *mut c_void,
    _file: *mut c_void,
    _args: *mut c_void,
) -> c_int {
    1
}
