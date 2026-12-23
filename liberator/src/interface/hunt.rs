use core::cell::UnsafeCell;
use core::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT;

use super::builds::{Home, Hunt, LoneWolf, Register, Start, Unlock};
use super::{at, context, in_image, mem, menu_since, play_page_since, ticks};

const COUNT: u32 = 0x3FFF_FFFF;
const SCAN_MS: u32 = 2000;
const RETRY_MS: u32 = 8000;
const MENU_MS: u32 = 6000;
const PLAY_PAGE_MS: u32 = 1500;
const LONE_WOLF: u64 = 5;
const LOCAL_SESSION: u32 = 2;
const OFFLINE: u32 = 0x80;
const ZERO: u32 = 0x40;

#[repr(align(16))]
struct Results(UnsafeCell<[[u8; 0x80]; 8]>);

unsafe impl Sync for Results {}

#[repr(align(16))]
struct Params([u8; 0x40]);

static COPIES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static DONE: AtomicU32 = AtomicU32::new(0);
static SCANNED: AtomicU32 = AtomicU32::new(0);
static TRIED: AtomicU32 = AtomicU32::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
static RESULTS: Results = Results(UnsafeCell::new([[0; 0x80]; 8]));
static RESULT: AtomicU32 = AtomicU32::new(0);

fn hunt() -> Option<&'static Hunt> {
    context().build.hunt.as_ref()
}

fn table() -> Option<&'static Unlock> {
    hunt()?.unlock.as_ref()
}

pub fn ready() -> bool {
    COPIES[0].load(Ordering::Relaxed) != 0
}

pub fn mark(entry: u64) -> bool {
    let class = mem::read::<u64>(entry);
    let copy = COPIES[0].load(Ordering::Relaxed);
    let Some(unlock) = table()
        .filter(|unlock| copy != 0 && (class == Some(at(unlock.class)) || class == Some(copy)))
    else {
        return false;
    };
    if class != Some(copy) && mem::write(entry, copy) {
        DONE.fetch_add(1, Ordering::Relaxed);
    }
    children(entry, unlock);
    true
}

fn children(entry: u64, unlock: &Unlock) {
    let (Some((class, _)), copy @ 1..) = (unlock.class2, COPIES[1].load(Ordering::Relaxed)) else {
        return;
    };
    let class = at(class);
    for offset in (8..0x200).step_by(8) {
        let Some(pointer) = mem::read::<u64>(entry + offset) else {
            return;
        };
        if !mem::readable(pointer, 0x40) {
            continue;
        }
        if mem::read::<u64>(pointer) == Some(class) {
            if mem::write(pointer, copy) {
                DONE.fetch_add(1, Ordering::Relaxed);
            }
            continue;
        }
        for index in 0..8 {
            let Some(child) = mem::read::<u64>(pointer + 8 * index) else {
                break;
            };
            if !mem::readable(child, 8) {
                break;
            }
            if mem::read::<u64>(child) == Some(class) && mem::write(child, copy) {
                DONE.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

fn prepare(unlock: &Unlock) -> bool {
    let wanted = [Some((unlock.class, unlock.slot)), unlock.class2];
    for (index, wanted) in wanted.into_iter().enumerate() {
        let Some((class, slot)) = wanted else {
            continue;
        };
        if COPIES[index].load(Ordering::Relaxed) != 0 {
            continue;
        }
        let class = at(class);
        if !mem::read::<u64>(class).is_some_and(in_image) {
            return false;
        }
        let Some(copy) = mem::class_copy(class) else {
            return false;
        };
        mem::write(copy + u64::from(slot), at(unlock.none));
        if let (0, Some(slot)) = (index, unlock.slot2) {
            mem::write(copy + u64::from(slot), at(unlock.none));
        }
        COPIES[index].store(copy, Ordering::Relaxed);
    }
    true
}

pub fn unlock() {
    let now = ticks();
    if now.wrapping_sub(SCANNED.load(Ordering::Relaxed)) < SCAN_MS {
        return;
    }
    SCANNED.store(now, Ordering::Relaxed);
    let Some(unlock) = table().filter(|&unlock| prepare(unlock)) else {
        return;
    };
    if context().build.tree.is_some() {
        return;
    }
    let (class, copy) = (at(unlock.class), COPIES[0].load(Ordering::Relaxed));
    let mut entries = [0; 32];
    let mut found = 0;
    mem::objects(class, copy, |object, _| {
        if found < entries.len() {
            entries[found] = object;
            found += 1;
        }
    });
    for &entry in &entries[..found] {
        if mem::read::<u64>(entry) == Some(class) && mem::write(entry, copy) {
            DONE.fetch_add(1, Ordering::Relaxed);
        }
        children(entry, unlock);
    }
}

pub fn flows() -> Option<()> {
    let flows = hunt()?.flows.as_ref()?;
    menu_since()?;
    let service = mem::read::<u64>(at(flows.service))?;
    let list = service + u64::from(flows.array);
    let array =
        mem::read::<u64>(list).filter(|_| mem::readable(service, u64::from(flows.array) + 0x10))?;
    let count = mem::read::<u32>(list + 8)? & COUNT;
    let (mut lone_wolf, mut operations) = (None, None);
    for index in 0..u64::from(count.min(32)) {
        let Some(flow) = mem::read::<u64>(array + 8 * index) else {
            break;
        };
        if !mem::readable(flow, 0x40) {
            continue;
        }
        let class = mem::read::<u64>(flow)?;
        if class == at(flows.lone_wolf) {
            lone_wolf = Some(flow);
        }
        if class == at(flows.operations) {
            operations = Some(flow);
        }
    }
    let strategy = u64::from(flows.strategy);
    let offline = mem::read::<u64>(operations? + strategy).filter(|&offline| offline != 0)?;
    let own = lone_wolf? + strategy;
    if mem::read::<u64>(own)? != offline {
        mem::write(own, offline);
    }
    Some(())
}

pub fn network() {
    let Some(network) = hunt().and_then(|hunt| hunt.network.as_ref()) else {
        return;
    };
    let unlocked = DONE.load(Ordering::Relaxed) > 0;
    if hunt().is_some_and(|hunt| hunt.unlock.is_some()) && !unlocked {
        return;
    }
    if ticks().wrapping_sub(TRIED.load(Ordering::Relaxed)) < RETRY_MS {
        return;
    }
    if !menu_since().is_some_and(|up| up >= MENU_MS) {
        return;
    }
    let listed = matches!(network.home, Home::List(_));
    if listed && !play_page_since().is_some_and(|built| built >= PLAY_PAGE_MS) {
        return;
    }
    let done = mem::attempt(|| unsafe {
        let Some(manager) = mem::read::<u64>(at(network.manager)).filter(|&manager| manager != 0)
        else {
            return;
        };
        let home = match network.home {
            Home::Function(function) => {
                let function: unsafe extern "system" fn(u64) -> u64 =
                    core::mem::transmute(at(function) as usize);
                function(manager)
            }
            Home::List(offset) => sessions(manager + u64::from(offset)),
        };
        if listed && STARTED.load(Ordering::Relaxed) || home != 0 {
            return;
        }
        STARTED.store(true, Ordering::Relaxed);
        TRIED.store(ticks(), Ordering::Relaxed);
        let mut params = Params([0; 0x40]);
        let params = params.0.as_mut_ptr();
        let result = RESULTS
            .0
            .get()
            .cast::<[u8; 0x80]>()
            .add(RESULT.fetch_add(1, Ordering::Relaxed) as usize % 8);
        result.write([0; 0x80]);
        let start: unsafe extern "system" fn(*mut u8, *mut c_void) =
            core::mem::transmute(at(network.start) as usize);
        if network.old {
            let fill: unsafe extern "system" fn(*mut u8, i32, u32, u8) -> *mut c_void =
                core::mem::transmute(at(network.params) as usize);
            fill(params, -1, 2, 0);
            start(params, core::ptr::null_mut());
            if let Some(release) = network.release {
                let release: unsafe extern "system" fn(*mut u8) =
                    core::mem::transmute(at(release) as usize);
                release(params);
            }
        } else {
            let fill: unsafe extern "system" fn(*mut u8, u32, u8, u32) -> *mut c_void =
                core::mem::transmute(at(network.params) as usize);
            fill(params, 2, 0, 0);
            start(
                params,
                if network.result {
                    result.cast()
                } else {
                    core::ptr::null_mut()
                },
            );
            let held = params.add(8).cast::<u64>().read_unaligned();
            if let (1.., Some(release)) = (held, network.release) {
                let release: unsafe extern "system" fn(u64) =
                    core::mem::transmute(at(release) as usize);
                release(held);
            }
        }
    });
    if !done {
        TRIED.store(ticks(), Ordering::Relaxed);
    }
}

fn sessions(list: u64) -> u64 {
    let (Some(array), Some(count)) = (mem::read::<u64>(list), mem::read::<u32>(list + 8)) else {
        return 0;
    };
    let mut home = 0;
    for index in 0..u64::from((count & 0xFFFF).min(64)) {
        let Some(session) = mem::read::<u64>(array + 8 * index) else {
            break;
        };
        if session != 0 && mem::read::<u32>(session + 8) == Some(1) && mem::readable(session, 0x10)
        {
            home = session;
        }
    }
    home
}

pub fn start(start: &Start, context: &mut CONTEXT) -> bool {
    match *start {
        Start::Request { from, to, .. } => {
            let kind = context.Rdx + 0x10;
            if mem::readable(context.Rdx, 0x20) && mem::read::<u32>(kind) == Some(from) {
                mem::write(kind, to);
            }
        }
        Start::Session { params, .. } => {
            let session = mem::read::<u64>(context.Rcx + u64::from(params))
                .filter(|&session| mem::readable(session, 0x30));
            if let Some(session) = session {
                if mem::read::<u32>(session + 0x20) == Some(LOCAL_SESSION) {
                    mem::set(session + 0x28, OFFLINE);
                }
            }
        }
        Start::Card { at: call, to } => {
            let page = mem::read::<u64>(context.R8 + 0x10);
            if let (true, Some(1), Some(page)) = (
                mem::readable(context.R8, 0x20),
                mem::read::<u8>(context.R8 + 0x18),
                page,
            ) {
                context.Rcx = page;
                context.Rdx = LONE_WOLF;
                context.Rsp -= 8;
                mem::write(context.Rsp, at(call) + 5);
                context.Rip = at(to);
                return false;
            }
        }
        Start::Local {
            kind, to, ref mode, ..
        } => {
            let kind = mem::read::<u8>(context.Rcx + u64::from(kind));
            if kind.map(u64::from) == Some(LONE_WOLF) {
                let mode = match mode {
                    Register::Rbx => &mut context.Rbx,
                    Register::R14 => &mut context.R14,
                };
                *mode = u64::from(LOCAL_SESSION);
                context.Rip = at(to);
                return false;
            }
        }
    }
    true
}

pub fn lone_wolf(lone_wolf: &LoneWolf, context: &mut CONTEXT) -> bool {
    match *lone_wolf {
        LoneWolf::Jump(_, to) => {
            context.Rip = at(to);
            false
        }
        LoneWolf::NotEqual(_) => {
            context.EFlags &= !ZERO;
            true
        }
    }
}
