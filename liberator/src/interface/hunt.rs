use core::cell::UnsafeCell;
use core::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::builds::{Card, Home, Hunt};
use super::{at, context, mem, ticks};

const COUNT: u32 = 0x3FFF_FFFF;
const LOOK_MS: u32 = 240;
const RETRY_MS: u32 = 8000;
const LONE_WOLF: u32 = 5;
const LOCAL_SESSION: u32 = 2;
const OFFLINE: u32 = 0x80;
const PARAMS: u64 = 0x80;
const CHOICE: u64 = 0x480;

type Operation = unsafe extern "system" fn(u64) -> u64;

#[repr(align(16))]
struct Results(UnsafeCell<[[u8; 0x80]; 8]>);

unsafe impl Sync for Results {}

#[repr(align(16))]
struct Params([u8; 0x40]);

static READY: AtomicBool = AtomicBool::new(false);
static OPEN: AtomicBool = AtomicBool::new(false);
static LOOKED: AtomicU32 = AtomicU32::new(0);
static TRIED: AtomicU32 = AtomicU32::new(0);
static RESULTS: Results = Results(UnsafeCell::new([[0; 0x80]; 8]));
static RESULT: AtomicU32 = AtomicU32::new(0);

fn hunt() -> Option<&'static Hunt> {
    context().build.hunt.as_ref()
}

fn card() -> Option<&'static Card> {
    hunt()?.card.as_ref()
}

pub fn hook() -> bool {
    let session = hunt().and_then(|hunt| hunt.session.as_ref());
    session.is_none_or(|session| session.hook(create as Operation as usize))
        && card().is_none_or(|card| card.open.hook(opened as Operation as usize))
}

pub fn ready() {
    READY.store(true, Ordering::Release);
    if hunt().is_some_and(|hunt| hunt.network.is_none()) {
        open();
    }
}

fn open() {
    if OPEN.swap(true, Ordering::Relaxed) {
        return;
    }
    for lock in hunt().map_or(&[][..], |hunt| hunt.locks) {
        mem::replace(at(lock.slot), at(lock.locked), at(lock.open));
    }
}

unsafe extern "system" fn create(operation: u64) -> u64 {
    if let Some(session) = mem::pointer(operation + PARAMS) {
        if mem::read::<u32>(session + 0x20) == Some(LOCAL_SESSION) {
            mem::set(session + 0x28, OFFLINE);
        }
    }
    let session = hunt().and_then(|hunt| hunt.session.as_ref()).unwrap();
    let original: Operation = core::mem::transmute(session.original());
    original(operation)
}

unsafe extern "system" fn opened(page: u64) -> u64 {
    let card = card().unwrap();
    flows();
    let original: Operation = core::mem::transmute(card.open.original());
    let result = original(page);
    let chosen_by = |page: u64| {
        let model = mem::pointer(mem::pointer(page + 0x18)?)?;
        Some(mem::pointer(model + CHOICE + 8)? + 0x28)
    };
    if let Some(receiver) = chosen_by(page) {
        mem::swap(
            receiver,
            at(card.chosen),
            chosen as Operation as usize as u64,
        );
    }
    result
}

unsafe extern "system" fn chosen(page: u64) -> u64 {
    let start: unsafe extern "system" fn(u64, u32) -> u64 =
        core::mem::transmute(at(card().unwrap().start) as usize);
    start(page, LONE_WOLF)
}

fn flows() -> Option<()> {
    let flows = hunt()?.flows.as_ref()?;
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

pub fn drawn(home: bool) {
    let Some(network) = hunt().and_then(|hunt| hunt.network.as_ref()) else {
        return;
    };
    if !home && (TRIED.load(Ordering::Relaxed) == 0 || OPEN.load(Ordering::Relaxed)) {
        return;
    }
    let now = ticks();
    let looked = LOOKED.load(Ordering::Relaxed);
    if now.wrapping_sub(looked) < LOOK_MS
        || LOOKED
            .compare_exchange(looked, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let done = mem::attempt(|| unsafe {
        let Some(manager) = mem::read::<u64>(at(network.manager)).filter(|&manager| manager != 0)
        else {
            return;
        };
        let present = match network.home {
            Home::Function(function) => {
                let function: unsafe extern "system" fn(u64) -> u64 =
                    core::mem::transmute(at(function) as usize);
                function(manager) != 0
            }
            Home::List(offset) => mem::read::<u32>(manager + u64::from(offset) + 8)
                .is_some_and(|count| count & 0xFFFF != 0),
        };
        if present {
            let done = || hunt().is_some_and(|hunt| hunt.flows.is_none()) || flows().is_some();
            if READY.load(Ordering::Acquire) && done() {
                open();
            }
            return;
        }
        let tried = TRIED.load(Ordering::Relaxed);
        if !home || tried != 0 && now.wrapping_sub(tried) < RETRY_MS {
            return;
        }
        TRIED.store(now.max(1), Ordering::Relaxed);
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
        TRIED.store(now.max(1), Ordering::Relaxed);
    }
}
