mod builds;
mod cards;
mod element;
mod flash;
mod gear;
mod home;
mod mem;
mod step;
mod topbar;
mod trap;
mod tree;

use core::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::{
    CreateThread, GetCurrentThread, SetThreadPriority, Sleep, THREAD_PRIORITY_BELOW_NORMAL,
};

use builds::{Build, Pages, TreeHook, BUILDS};

pub(crate) struct Context {
    pub base: u64,
    pub build: &'static Build,
}

static CONTEXT: OnceLock<Context> = OnceLock::new();
static MENU_UP: AtomicU32 = AtomicU32::new(0);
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

pub(crate) fn menu_up() {
    let _ = MENU_UP.compare_exchange(0, ticks().max(1), Ordering::Relaxed, Ordering::Relaxed);
}

fn since(mark: &AtomicU32) -> Option<u32> {
    match mark.load(Ordering::Relaxed) {
        0 => None,
        marked => Some(ticks().wrapping_sub(marked)),
    }
}

pub(crate) fn menu_since() -> Option<u32> {
    since(&MENU_UP)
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
        None => watch_flash(build),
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
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    if build.flash.is_some() {
        spawn(flash::walk);
    }
    loop {
        unsafe { Sleep(500) };
        tree::apply(false);
    }
}

fn watch_flash(build: &'static Build) {
    let hook = build.tree.as_ref().map(|tree| &tree.hook);
    let mut filled = false;
    match hook {
        Some(&TreeHook::Builder(builder)) => trap::set_return(at(builder)),
        Some(TreeHook::Fill(_)) => {
            for _ in 0..2000 {
                if let Some(fill) = tree::setup() {
                    trap::set_return(fill);
                    filled = true;
                    break;
                }
                unsafe { Sleep(5) };
            }
        }
        None => {}
    }
    trap::arm_others();
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    spawn(flash::walk);
    let mut tick = 0u32;
    loop {
        tick = tick.wrapping_add(1);
        unsafe { Sleep(30) };
        if tick.is_multiple_of(8) {
            tree::apply(false);
            if !filled && matches!(hook, Some(TreeHook::Fill(_))) {
                filled = tree::setup().is_some();
            }
        }
        let alive = flash::tiles();
        if alive > 0 {
            menu_up();
        }
    }
}

fn returned(object: u64) {
    if context().build.pages.is_none() {
        tree::built(object);
    } else if object != 0 {
        step::after(object);
    }
}
