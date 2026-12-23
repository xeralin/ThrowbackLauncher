mod builds;
mod cards;
mod element;
mod flash;
mod home;
mod mem;
mod step;
mod topbar;
mod trap;

use core::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::{CreateThread, Sleep};

use builds::{Build, Pages, BUILDS};

pub(crate) struct Context {
    pub base: u64,
    pub build: &'static Build,
}

static CONTEXT: OnceLock<Context> = OnceLock::new();
pub(crate) fn context() -> &'static Context {
    CONTEXT.get().unwrap()
}

pub(crate) fn pages() -> &'static Pages {
    context().build.pages.as_ref().unwrap()
}

pub(crate) fn at(offset: u32) -> u64 {
    context().base + u64::from(offset)
}

pub(crate) fn in_image(address: u64) -> bool {
    let context = context();
    (context.base..context.base + u64::from(context.build.image_size)).contains(&address)
}

pub(crate) fn ticks() -> u32 {
    unsafe { GetTickCount() }
}

pub(crate) fn quiet(work: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(work));
}

pub fn attach() {
    let base = unsafe { GetModuleHandleW(core::ptr::null()) } as u64;
    let Some(build) =
        image_size(base).and_then(|size| BUILDS.iter().find(|build| build.image_size == size))
    else {
        return;
    };
    let context = Context { base, build };
    if CONTEXT.set(context).is_err() {
        return;
    }
    trap::install();
    spawn(work);
}

fn spawn(work: fn()) {
    unsafe {
        CloseHandle(CreateThread(
            core::ptr::null(),
            0,
            Some(worker),
            work as *const c_void,
            0,
            core::ptr::null_mut(),
        ))
    };
}

pub fn thread_attach() {
    trap::arm_current();
}

fn image_size(base: u64) -> Option<u32> {
    let header = base + u64::from(mem::read::<u32>(base + 0x3C)?);
    mem::read(header + 0x50)
}

unsafe extern "system" fn worker(work: *mut c_void) -> u32 {
    quiet(core::mem::transmute::<*mut c_void, fn()>(work));
    0
}

fn work() {
    let build = context().build;
    match &build.pages {
        Some(pages) => {
            if unpacked(pages) {
                trap::set_return(at(pages.step));
                watch_pages(build);
            }
        }
        None => flash::walk(),
    }
}

fn unpacked(pages: &Pages) -> bool {
    let mut code = [0; 8];
    let code = &mut code[..pages.prologue.len()];
    for _ in 0..20000 {
        if mem::copy(at(pages.step), code) && code == pages.prologue {
            return true;
        }
        unsafe { Sleep(1) };
    }
    false
}

fn watch_pages(build: &'static Build) {
    trap::arm_others();
    if build.flash.is_some() {
        spawn(flash::walk);
    }
}

fn returned(object: u64) {
    if object != 0 {
        step::after(object);
    }
}
