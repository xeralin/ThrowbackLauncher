mod args;
mod interface;
mod own;
mod relocate;
mod runtime;
mod scan_build;
mod shadow;
mod tables;
mod tree;
mod unlock;

use core::ffi::c_void;
use core::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, HMODULE};
use windows_sys::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_THREAD_ATTACH};
use windows_sys::Win32::System::Threading::CreateThread;

#[global_allocator]
static MEMORY: own::Memory = own::Memory;

unsafe extern "system" fn start(_: *mut c_void) -> u32 {
    own::thread();
    let _ = std::panic::catch_unwind(runtime::run);
    0
}

#[no_mangle]
extern "system" fn DllMain(module: HMODULE, reason: u32, _reserved: *mut c_void) -> i32 {
    match reason {
        DLL_PROCESS_ATTACH => {
            own::image(module);
            let args = args::read();
            interface::attach(interface::Config {
                accent: args.as_ref().and_then(|args| args.accent),
                event_backgrounds: args.is_some_and(|args| args.event_backgrounds),
            });
            unsafe { CloseHandle(CreateThread(null(), 0, Some(start), null(), 0, null_mut())) };
        }
        DLL_THREAD_ATTACH => interface::thread_attach(),
        _ => {}
    }
    1
}
