mod builds;
mod cards;
mod color;
mod element;
mod end_match;
mod events;
mod flash;
mod gear;
mod home;
mod hunt;
mod intro;
mod mem;
mod quit;
mod shortcut;
mod step;
mod topbar;
mod tree;
mod watermark;

use core::ffi::c_void;
use core::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::{CreateThread, Sleep};

use builds::{Build, Pages, Patch, BUILDS};
use color::Accent;
pub use end_match::end_match;
pub use mem::replace;

pub struct Config {
    pub accent: Option<u32>,
    pub event_backgrounds: bool,
}

pub(crate) struct Context {
    pub base: u64,
    pub build: &'static Build,
    pub accent: Option<Accent>,
    pub event_backgrounds: bool,
}

static CONTEXT: OnceLock<Context> = OnceLock::new();
static MENU_UP: AtomicU32 = AtomicU32::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);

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

pub(crate) fn menu_since() -> Option<u32> {
    match MENU_UP.load(Ordering::Relaxed) {
        0 => None,
        marked => Some(ticks().wrapping_sub(marked)),
    }
}

pub(crate) fn quiet(work: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(work));
}

pub fn attach(config: Config) {
    mem::init();
    let base = unsafe { GetModuleHandleW(core::ptr::null()) } as u64;
    let Some(build) =
        image_size(base).and_then(|size| BUILDS.iter().find(|build| build.image_size == size))
    else {
        return;
    };
    let context = Context {
        base,
        build,
        accent: config.accent.map(color::accent),
        event_backgrounds: config.event_backgrounds,
    };
    if CONTEXT.set(context).is_err() {
        return;
    }
    mem::guard();
    spawn(hook);
    spawn(events::run);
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

pub fn apply_patches() {
    let Some(context) = CONTEXT.get() else {
        return;
    };
    STARTED.store(true, Ordering::Release);
    let mut done = true;
    for patch in context.build.patches {
        done &= patched(patch);
    }
    if done {
        hunt::ready();
    }
    quit::enable();
    end_match::enable();
}

pub fn update_watermark() {
    watermark::request();
}

fn image_size(base: u64) -> Option<u32> {
    let header = base + u64::from(mem::read::<u32>(base + 0x3C)?);
    mem::read(header + 0x50)
}

unsafe extern "system" fn worker(work: *mut c_void) -> u32 {
    quiet(core::mem::transmute::<*mut c_void, fn()>(work));
    0
}

pub(crate) struct Section {
    pub range: Range<u64>,
    pub flags: u32,
}

pub(crate) fn sections() -> impl Iterator<Item = Section> {
    let base = context().base;
    let header = base + u64::from(mem::read::<u32>(base + 0x3C).unwrap_or(0));
    let count = u64::from(mem::read::<u16>(header + 6).unwrap_or(0));
    let first = header + 24 + u64::from(mem::read::<u16>(header + 20).unwrap_or(0));
    (0..count).filter_map(move |index| {
        let section = first + 40 * index;
        let low = base + u64::from(mem::read::<u32>(section + 12)?);
        Some(Section {
            range: low..low + u64::from(mem::read::<u32>(section + 8)?),
            flags: mem::read(section + 36)?,
        })
    })
}

fn hook() {
    let pages = |pages| step::hook(pages) && color::hook(pages);
    loop {
        let started = STARTED.load(Ordering::Acquire);
        let set = [
            flash::hook(),
            intro::hook(),
            tree::hook(),
            hunt::hook(),
            watermark::hook(),
            context().build.pages.as_ref().is_none_or(pages),
        ];
        if started || !set.contains(&false) {
            return;
        }
        unsafe { Sleep(1) };
    }
}

pub(crate) fn patched(patch: &Patch) -> bool {
    let address = at(patch.at);
    let mut held = [0u8; 48];
    let held = &mut held[..patch.bytes.len().max(patch.expect.len())];
    mem::copy(address, held)
        && (held.starts_with(patch.bytes)
            || held.starts_with(patch.expect) && mem::patch(address, patch.bytes))
}
