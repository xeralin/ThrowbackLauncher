use core::arch::global_asm;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
use windows_sys::Win32::System::Threading::Sleep;

use super::builds::{Events, Gate, Online, Patch, Session};
use super::{at, context, mem, menu_since, sections};

const GROUP: &str = "r6-discovery-events";
const END: &str = "2035-01-01T00:00:00.000Z";
const EPOCH: &str = "1970-01-01T00:00:01.000Z";
const START: &str = "2000-01-01T00:00:00.000Z";
const FOREVER: u64 = 0x7FFF_FFFF_FFFF_FFFF;
const WAIT_MS: u32 = 50;
const KEEP_MS: u32 = 2000;
const EXECUTABLE: u32 = 0x2000_0000;
const JUMP_RBX: [u8; 2] = [0xFF, 0xE3];
const STRING: u64 = 0x405 << 48;
const OBJECT: u64 = 3 << 48;
const ARRAY: u64 = 4 << 48;
const TRUE: u64 = 0xA << 48;
const TRUE_NODE: u64 = 1;
const STRING_NODE: u64 = 4;
const ARRAY_NODE: u64 = 5;
const OBJECT_NODE: u64 = 6;
const KEY_CAPACITY: u64 = 31;

global_asm!(
    ".globl interface_call",
    "interface_call:",
    "push rbx",
    "sub rsp, 0x20",
    "lea rbx, [rip + 2f]",
    "mov rax, rcx",
    "push rdx",
    "mov rcx, r8",
    "mov rdx, r9",
    "mov r8, [rsp + 0x58]",
    "mov r9, [rsp + 0x60]",
    "jmp rax",
    "2:",
    "add rsp, 0x20",
    "pop rbx",
    "ret",
    ".globl interface_online",
    "interface_online:",
    "lea r10, [rip + {online}]",
    "mov rax, [rsp]",
    "cmp rax, [r10]",
    "je 2f",
    "cmp rax, [r10 + 8]",
    "je 2f",
    "cmp rax, [r10 + 16]",
    "je 2f",
    "cmp rax, [r10 + 24]",
    "je 2f",
    "jmp qword ptr [r10 + 32]",
    "2:",
    "mov eax, 0x111",
    "ret",
    ".globl interface_gate",
    "interface_gate:",
    "lea r10, [rip + {gate}]",
    "mov rax, [rsp]",
    "cmp rax, [r10]",
    "jne 2f",
    "mov rax, [rsp + 0x30]",
    "cmp rax, [r10 + 8]",
    "jne 2f",
    "mov eax, 1",
    "ret",
    "2:",
    "jmp qword ptr [r10 + 16]",
    online = sym ONLINE,
    gate = sym GATE,
);

extern "C" {
    fn interface_call(
        function: u64,
        gadget: u64,
        first: u64,
        second: u64,
        third: u64,
        fourth: u64,
    ) -> u64;
    fn interface_online();
    fn interface_gate();
}

static ONLINE: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
static GATE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static GATE_NAME: AtomicU32 = AtomicU32::new(0);
static GATE_PASSED: AtomicBool = AtomicBool::new(false);
static GADGET: AtomicU64 = AtomicU64::new(0);
static ART: AtomicBool = AtomicBool::new(false);

enum Pass {
    Wait,
    Applied(u64),
    Off,
}

pub fn run() {
    let Some(events) = &context().build.events else {
        return;
    };
    unsafe { Sleep(WAIT_MS) };
    if !unsafe { GetModuleHandleA(c"HeatedMetal.dll".as_ptr().cast()) }.is_null() {
        return;
    }
    let background = context()
        .event_backgrounds
        .then(|| pick(events.backgrounds))
        .flatten();
    if events.tree && background.is_none() {
        return;
    }
    let mut node = 0;
    loop {
        match pass(events, background, node) {
            Pass::Wait => {}
            Pass::Applied(applied) => {
                node = applied;
                ART.store(background.is_some(), Ordering::Relaxed);
            }
            Pass::Off => {
                ART.store(false, Ordering::Relaxed);
                return;
            }
        }
        unsafe { Sleep(if node == 0 { WAIT_MS } else { KEEP_MS }) };
    }
}

pub fn art() -> bool {
    ART.load(Ordering::Relaxed)
}

fn pick(backgrounds: &'static [&'static str]) -> Option<&'static str> {
    let ticks = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.subsec_nanos() / 100);
    backgrounds
        .get(ticks as usize % backgrounds.len().max(1))
        .copied()
}

fn pass(events: &Events, background: Option<&str>, node: u64) -> Pass {
    for patch in events.patches {
        if patched(patch) {
            continue;
        }
        if menu_since().is_none() {
            return Pass::Wait;
        }
        return Pass::Off;
    }
    apply(events, background, node).unwrap_or(Pass::Wait)
}

fn patched(patch: &Patch) -> bool {
    let address = at(patch.at);
    let mut held = [0u8; 8];
    let held = &mut held[..patch.bytes.len().max(patch.expect.len())];
    mem::copy(address, held)
        && (held.starts_with(patch.bytes)
            || held.starts_with(patch.expect) && mem::patch(address, patch.bytes))
}

fn apply(events: &Events, background: Option<&str>, node: u64) -> Option<Pass> {
    let session = events.session.as_ref();
    if let Some(session) = session {
        valid(events, session)?;
    }
    let store = match store(events) {
        Some(store) => store,
        None => {
            fetch(events, session?)?;
            store(events)?
        }
    };
    if let Some(gate) = &events.gate {
        open(gate)?;
    }
    if let Some(online) = session.and_then(|session| session.online.as_ref()) {
        connect(online)?;
    }
    let head = mem::pointer(store)?;
    let size = mem::read::<u64>(store + 8)?;
    let root = mem::read::<u64>(head + 8)?;
    if size != 0 {
        if size == 1 && root == node {
            return Some(Pass::Applied(node));
        }
        return Some(Pass::Off);
    }
    let start = if session.is_some() { EPOCH } else { START };
    let document = if events.tree {
        tree(background, start)
    } else {
        values(events, background, start)
    };
    let node = publish(events, store, head, root, document)?;
    Some(Pass::Applied(node))
}

fn follow(events: &Events, offsets: &[u32]) -> Option<u64> {
    let mut pointer = mem::read::<u64>(at(events.root))?;
    for &offset in offsets {
        if !mem::plausible(pointer) {
            return None;
        }
        pointer = mem::read::<u64>(pointer + u64::from(offset))?;
    }
    mem::plausible(pointer).then_some(pointer)
}

fn valid(events: &Events, session: &Session) -> Option<()> {
    let path = [
        events.chain,
        session.next,
        0,
        0,
        session.access,
        0x30,
        session.inner,
        session.field,
    ];
    let object = follow(events, &path).filter(|&object| mem::readable(object, 0x80))?;
    let ticket = mem::pointer(object + u64::from(session.ticket))?;
    let length = mem::read::<u64>(ticket + 0x20)?;
    let capacity = mem::read::<u64>(ticket + 0x28)?;
    let expiry = object + u64::from(session.expiry);
    if mem::read::<u64>(expiry)? != FOREVER {
        mem::write(object + u64::from(session.flags), [1u8, 1]);
        mem::write(expiry, FOREVER);
        if length == 0 && capacity < 0x10 {
            mem::write(ticket + 0x10, [b'0', 0]);
            mem::write(ticket + 0x20, 1u64);
        }
    }
    Some(())
}

fn store(events: &Events) -> Option<u64> {
    let (next, inner) = events
        .session
        .as_ref()
        .map_or((0x10, 0x20), |session| (session.next, session.inner));
    let path = [
        events.chain,
        next,
        0,
        events.field,
        events.holder,
        events.field,
        inner,
    ];
    let map = follow(events, &path)? + u64::from(events.map);
    mem::readable(map, 16).then_some(map)
}

fn fetch(events: &Events, session: &Session) -> Option<u64> {
    let accessor = at(session.accessor?);
    let owner = follow(events, &[events.chain, session.next, 0])?;
    mem::read::<u64>(owner)?;
    call(accessor, [owner, 0, 0, 0])
}

fn call(function: u64, [first, second, third, fourth]: [u64; 4]) -> Option<u64> {
    let gadget = gadget()?;
    let mut result = 0;
    mem::attempt(|| {
        result = unsafe { interface_call(function, gadget, first, second, third, fourth) };
    })
    .then_some(result)
}

fn gadget() -> Option<u64> {
    let known = GADGET.load(Ordering::Relaxed);
    if known != 0 {
        return Some(known);
    }
    let mut page = [0u8; 0x1000];
    for section in sections().filter(|section| section.flags & EXECUTABLE != 0) {
        for start in section.range.clone().step_by(page.len()) {
            if !mem::copy(start, &mut page) {
                continue;
            }
            let found = page.windows(2).position(|pair| pair == JUMP_RBX);
            if let Some(found) = found.map(|found| start + found as u64) {
                if found + 1 < section.range.end {
                    GADGET.store(found, Ordering::Relaxed);
                    return Some(found);
                }
            }
        }
    }
    None
}

fn open(gate: &Gate) -> Option<()> {
    if GATE_PASSED.load(Ordering::Relaxed) {
        return Some(());
    }
    let location = at(gate.location);
    let lookup = mem::read::<u64>(location + 0x18).filter(|&lookup| lookup != 0)?;
    let key = mem::read::<u64>(location + 0x10)? & !3;
    GATE_NAME.store(gate.name, Ordering::Relaxed);
    let service = call(lookup, [location, key, GATE_NAME.as_ptr() as u64, 0])
        .filter(|&service| mem::plausible(service))?;
    let class = mem::pointer(service)?;
    let slot = u64::from(gate.slot);
    let previous = mem::read::<u64>(class + slot)?;
    let copy = mem::class_copy(class)?;
    for (held, value) in GATE
        .iter()
        .zip([at(gate.helper), at(gate.caller), previous])
    {
        held.store(value, Ordering::Relaxed);
    }
    mem::write(copy + slot, interface_gate as *const () as u64);
    mem::write(service, copy);
    GATE_PASSED.store(true, Ordering::Relaxed);
    Some(())
}

fn connect(online: &Online) -> Option<()> {
    let service = mem::pointer(at(online.service))?;
    let class = mem::read::<u64>(service)?;
    let slot = u64::from(online.slot);
    let stub = interface_online as *const () as u64;
    let previous = mem::read::<u64>(class + slot)?;
    if previous == stub {
        return Some(());
    }
    let copy = mem::class_copy(class)?;
    for (held, &caller) in ONLINE.iter().zip(online.callers) {
        held.store(at(caller), Ordering::Relaxed);
    }
    ONLINE[4].store(previous, Ordering::Relaxed);
    mem::write(copy + slot, stub);
    mem::write(service, copy).then_some(())
}

fn take(len: u64) -> u64 {
    vec![0u128; len.div_ceil(16).max(1) as usize]
        .leak()
        .as_mut_ptr() as u64
}

fn put<T>(address: u64, value: T) {
    unsafe { (address as *mut T).write_unaligned(value) };
}

fn text(text: &str) -> u64 {
    let copy = take(text.len() as u64 + 1);
    unsafe { core::ptr::copy_nonoverlapping(text.as_ptr(), copy as *mut u8, text.len()) };
    copy
}

fn fields<'a>(id: &'a str, start: &'a str) -> [(&'static str, Option<&'a str>); 7] {
    [
        ("eventId", Some(id)),
        ("enabled", None),
        ("description", Some("")),
        ("startDate", Some(start)),
        ("publicationDate", Some(start)),
        ("stopDate", Some(END)),
        ("retractionDate", Some(END)),
    ]
}

fn offered(events: &Events) -> impl Iterator<Item = &'static str> + '_ {
    events.playlists.iter().copied()
}

fn value(address: u64, size: u32, capacity: u32, tagged: u64) {
    put(address, size);
    put(address + 4, capacity);
    put(address + 8, tagged);
}

fn string(address: u64, held: &str) {
    value(address, held.len() as u32, 0, STRING | text(held));
}

fn object(address: u64, members: u32) -> u64 {
    let list = take(32 * u64::from(members));
    value(address, members, members, OBJECT | list);
    list
}

fn array(address: u64, len: u32) -> u64 {
    let list = take(16 * u64::from(len));
    value(address, len, len, ARRAY | list);
    list
}

fn event(address: u64, id: &str, start: &str) {
    let members = object(address, 7);
    for (member, (name, held)) in (members..).step_by(32).zip(fields(id, start)) {
        string(member, name);
        match held {
            Some(held) => string(member + 16, held),
            None => value(member + 16, 0, 0, TRUE),
        }
    }
}

fn values(events: &Events, background: Option<&str>, start: &str) -> u64 {
    let root = take(16);
    let members = object(root, 4);
    string(members, "tiles");
    array(members + 16, 0);
    string(members + 32, "backgrounds");
    let list = array(members + 48, u32::from(background.is_some()));
    if let Some(id) = background {
        event(list, id, start);
    }
    string(members + 64, "modals");
    array(members + 80, 0);
    string(members + 96, "customgames");
    let list = array(members + 112, offered(events).count() as u32);
    for (entry, id) in (list..).step_by(16).zip(offered(events)) {
        event(entry, id, start);
    }
    root
}

fn node(kind: u64, name: Option<&str>, held: Option<&str>, kids: &[u64]) -> u64 {
    let node = take(0x70);
    for pair in kids.windows(2) {
        put(pair[0], pair[1]);
        put(pair[1] + 8, pair[0]);
    }
    put(node + 0x10, kids.first().copied().unwrap_or(0));
    put(node + 0x18, kind);
    put(node + 0x20, held.map_or(0, text));
    put(node + 0x50, name.map_or(0, text));
    node
}

fn tree(background: Option<&str>, start: &str) -> u64 {
    let background = background.map(|id| {
        let kids = fields(id, start).map(|(name, held)| {
            let kind = if held.is_some() {
                STRING_NODE
            } else {
                TRUE_NODE
            };
            node(kind, Some(name), held, &[])
        });
        node(OBJECT_NODE, None, None, &kids)
    });
    let kids = [
        node(ARRAY_NODE, Some("tiles"), None, &[]),
        node(ARRAY_NODE, Some("backgrounds"), None, background.as_slice()),
        node(ARRAY_NODE, Some("modals"), None, &[]),
    ];
    node(OBJECT_NODE, None, None, &kids)
}

fn publish(events: &Events, store: u64, head: u64, root: u64, document: u64) -> Option<u64> {
    let node = take(0x80);
    let name = text(GROUP);
    if events.session.is_some() {
        let key = take(0x40);
        put(key + 0x10, name);
        put(key + 0x20, GROUP.len() as u64);
        put(key + 0x28, KEY_CAPACITY);
        put(node + 0x20, key);
        if events.tree {
            put(node + 0x40, document);
        } else {
            let holder = take(0x20);
            put(holder + 0x10, document);
            put(node + 0x38, holder);
        }
    } else {
        let key = take(0x20);
        put(key, name);
        put(key + 0x10, GROUP.len() as u64);
        put(key + 0x18, KEY_CAPACITY);
        let wrapper = take(0x20);
        put(wrapper + 0x18, document);
        put(node + 0x20, key);
        put(node + 0x40, wrapper);
    }
    put(node, head);
    put(node + 8, head);
    put(node + 0x10, head);
    put(node + 0x18, 1u8);
    if mem::read::<u64>(store + 8)? != 0 || !mem::swap(head + 8, root, node)? {
        return None;
    }
    mem::write(head, node);
    mem::write(head + 0x10, node);
    mem::write(store + 8, 1u64);
    Some(node)
}
