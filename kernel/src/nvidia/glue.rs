//! nv_* functions: what kernel-open/nvidia/nv*.c provide on Linux.
#![allow(non_upper_case_globals)]
use core::ffi::c_void;
use super::os::*;

/// SMBIOS chassis type is laptop/notebook: this is a desktop.
#[unsafe(no_mangle)] pub extern "C" fn nv_is_chassis_notebook() -> u8 { 0 }
/// No battery on this desktop (Linux walks the ACPI namespace for one).
#[unsafe(no_mangle)] pub extern "C" fn nv_acpi_is_battery_present() -> u8 { 0 }
/// S0ix (modern standby) is a laptop feature; desktops use S3.
#[unsafe(no_mangle)] pub extern "C" fn nv_platform_supports_s0ix() -> u8 { 0 }
