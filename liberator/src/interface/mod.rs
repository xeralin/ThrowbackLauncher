mod builds;
mod cards;
mod color;
mod element;
mod events;
mod flash;
mod gear;
mod home;
mod hunt;
mod mem;
mod step;
mod topbar;
mod trap;
mod tree;
mod watermark;

use core::ffi::c_void;
use core::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::{
    CreateThread, GetCurrentThread, SetThreadPriority, Sleep, THREAD_PRIORITY_BELOW_NORMAL,
};

use builds::{Build, LoneWolf, Pages, Patch, Start, TreeHook, BUILDS};
use color::Accent;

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
static PLAY_PAGE: AtomicU32 = AtomicU32::new(0);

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

pub(crate) fn play_page() {
    let _ = PLAY_PAGE.compare_exchange(0, ticks().max(1), Ordering::Relaxed, Ordering::Relaxed);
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

pub(crate) fn play_page_since() -> Option<u32> {
    since(&PLAY_PAGE)
}

pub(crate) fn quiet(work: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(work));
}

pub fn attach(config: Config) {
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
    mem::init();
    trap::install();
    spawn(work);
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

pub fn thread_attach() {
    trap::thread_started();
}

pub fn apply_patches() {
    let Some(context) = CONTEXT.get() else {
        return;
    };
    for patch in context.build.patches {
        patched(patch);
    }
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

fn breakpoints(build: &Build) {
    let start = build.hunt.as_ref().and_then(|hunt| hunt.start.as_ref());
    let lone_wolf = build.hunt.as_ref().and_then(|hunt| hunt.lone_wolf.as_ref());
    if let Some(start) = start {
        trap::set(1, at(start_at(start)));
    }
    if let Some(lone_wolf) = lone_wolf {
        trap::set(3, at(lone_wolf_at(lone_wolf)));
    }
    if let Some(watermark) = &build.watermark {
        trap::set(2, at(watermark.hook));
    }
    trap::arm_threads();
}

fn lone_wolf_at(lone_wolf: &LoneWolf) -> u32 {
    match *lone_wolf {
        LoneWolf::Jump(at, _) | LoneWolf::NotEqual(at) => at,
    }
}

fn start_at(start: &Start) -> u32 {
    match *start {
        Start::Request { at, .. }
        | Start::Session { at, .. }
        | Start::Card { at, .. }
        | Start::Local { at, .. } => at,
    }
}

pub(crate) fn patched(patch: &Patch) -> bool {
    let address = at(patch.at);
    let mut held = [0u8; 8];
    let held = &mut held[..patch.bytes.len().max(patch.expect.len())];
    mem::copy(address, held)
        && (held.starts_with(patch.bytes)
            || held.starts_with(patch.expect) && mem::patch(address, patch.bytes))
}

fn housekeep() {
    hunt::unlock();
    hunt::flows();
    hunt::network();
    tree::apply(false);
}

fn watch_pages(build: &'static Build) {
    breakpoints(build);
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    if build.flash.is_some() {
        spawn(flash::walk);
    }
    loop {
        for round in 0..5 {
            unsafe { Sleep(100) };
            if round == 0 {
                housekeep();
            }
            if let Some(accent) = context().accent {
                color::late(accent);
            }
        }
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
    hunt::unlock();
    breakpoints(build);
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    spawn(flash::walk);
    let mut tick = 0u32;
    loop {
        tick = tick.wrapping_add(1);
        unsafe { Sleep(30) };
        if tick.is_multiple_of(8) {
            housekeep();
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

unsafe fn reached(address: u64, context: &mut CONTEXT) -> bool {
    let build = self::context().build;
    if let Some(watermark) = build
        .watermark
        .as_ref()
        .filter(|watermark| address == at(watermark.hook))
    {
        watermark::frame(watermark, context);
        return true;
    }
    let hunt = build.hunt.as_ref();
    if let Some(lone_wolf) = hunt
        .and_then(|hunt| hunt.lone_wolf.as_ref())
        .filter(|&lone_wolf| address == at(lone_wolf_at(lone_wolf)))
    {
        return hunt::lone_wolf(lone_wolf, context);
    }
    match hunt.and_then(|hunt| hunt.start.as_ref()) {
        Some(start) if address == at(start_at(start)) => hunt::start(start, context),
        _ => true,
    }
}

fn returned(object: u64) {
    if context().build.pages.is_none() {
        tree::built(object);
    } else if object != 0 {
        step::after(object);
    }
}
