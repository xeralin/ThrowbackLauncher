use super::builds::Shortcut;
use super::tree::{shorten, vector};
use super::{at, context, mem};

const PATH: u64 = 0x48;
const CUSTOM_GAME: u64 = 3 << 32 | 2;

type Start = unsafe extern "system" fn(u64, u64) -> u64;
type Open = unsafe extern "system" fn(u64, u64) -> u64;

fn shortcut() -> &'static Shortcut {
    let tree = context().build.tree.as_ref().unwrap();
    tree.shortcut.as_ref().unwrap()
}

pub fn enable(shortcut: &Shortcut) {
    mem::replace(
        at(shortcut.slot),
        at(shortcut.start),
        start as *const () as u64,
    );
}

unsafe extern "system" fn start(menu: u64, shown: u64) -> u64 {
    let shortcut = shortcut();
    let callback = menu + u64::from(shortcut.callback);
    if mem::read::<u64>(callback) == Some(at(shortcut.open)) {
        mem::write(callback, open as *const () as u64);
    }
    let original: Start = core::mem::transmute(at(shortcut.start) as usize);
    original(menu, shown)
}

unsafe extern "system" fn open(menu: u64, request: u64) -> u64 {
    if let Some((pages, 2)) = vector(request + PATH) {
        if mem::read::<u64>(pages) == Some(CUSTOM_GAME) {
            shorten(request + PATH, 1);
        }
    }
    let original: Open = core::mem::transmute(at(shortcut().open) as usize);
    original(menu, request)
}
