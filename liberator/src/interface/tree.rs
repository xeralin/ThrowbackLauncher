use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::builds::{Tree, TreeHook};
use super::mem::Plain;
use super::{at, context, hunt, in_image, mem, menu_since, menu_up, quiet, ticks};

const COUNT: u32 = 0x3FFF_FFFF;
const EARLY_MS: u32 = 300;
const LATE_MS: u32 = 2000;
const SETTLED_MS: u32 = 20000;

type Fill = unsafe extern "system" fn(u64, u64, u64, u64) -> u64;

struct Wrapped {
    class: AtomicU64,
    fill: AtomicU64,
}

impl Wrapped {
    const fn new() -> Self {
        Self {
            class: AtomicU64::new(0),
            fill: AtomicU64::new(0),
        }
    }

    fn class(&self) -> Option<u64> {
        Some(self.class.load(Ordering::Relaxed)).filter(|&class| class != 0)
    }

    fn wrap(&self, class: u64, slot: u32, wrapper: Fill) -> Option<u64> {
        let fill = mem::read::<u64>(class + u64::from(slot))?;
        let copy = mem::class_copy(class)?;
        self.fill.store(fill, Ordering::Relaxed);
        mem::write(copy + u64::from(slot), wrapper as usize as u64);
        self.class.store(copy, Ordering::Relaxed);
        Some(copy)
    }

    unsafe fn call(&self, this: u64, a: u64, b: u64, c: u64) -> u64 {
        let fill: Fill = core::mem::transmute(self.fill.load(Ordering::Relaxed) as usize);
        fill(this, a, b, c)
    }
}

struct Pairs {
    locals: [(u64, u64); 8],
    next_local: usize,
    multiplayers: [(u64, u64); 8],
    next_multiplayer: usize,
}

static CUSTOM_GAME: Wrapped = Wrapped::new();
static LOCAL: Wrapped = Wrapped::new();
static LOCAL_CLASS: AtomicU64 = AtomicU64::new(0);
static MULTIPLAYER: Wrapped = Wrapped::new();
static SCANNED: AtomicU32 = AtomicU32::new(0);
static ROOTS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static NEXT_ROOT: AtomicU32 = AtomicU32::new(0);
static MUTED: Mutex<[(u64, u64); 8]> = Mutex::new([(0, 0); 8]);
static PAIRS: Mutex<Pairs> = Mutex::new(Pairs {
    locals: [(0, 0); 8],
    next_local: 0,
    multiplayers: [(0, 0); 8],
    next_multiplayer: 0,
});

fn tree() -> &'static Tree {
    context().build.tree.as_ref().unwrap()
}

fn pairs() -> MutexGuard<'static, Pairs> {
    PAIRS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn vector(at: u64) -> Option<(u64, u32)> {
    Some((mem::read(at)?, mem::read::<u32>(at + 8)? & COUNT))
}

fn shorten(at: u64, len: u32) {
    if let Some(old) = mem::read::<u32>(at + 8) {
        mem::write(at + 8, old & !COUNT | len);
    }
}

fn remove<T: Plain>(at: u64, index: u32) {
    let Some((slots, len)) = vector(at) else {
        return;
    };
    if index >= len || len > 32 {
        return;
    }
    let size = size_of::<T>() as u64;
    for next in u64::from(index) + 1..u64::from(len) {
        let slot = slots + size * next;
        if let Some(moved) = mem::read::<T>(slot) {
            mem::write(slot - size, moved);
        }
    }
    shorten(at, len - 1);
}

fn list(node: u64) -> Option<(u64, u32)> {
    vector(node + u64::from(tree().kids))
}

fn is_custom_game(entry: u64) -> bool {
    mem::read::<u64>(entry)
        .is_some_and(|class| class == at(tree().custom_game) || CUSTOM_GAME.class() == Some(class))
}

fn is_multiplayer(entry: u64) -> bool {
    let Some(multiplayer) = tree().multiplayer else {
        return false;
    };
    mem::read::<u64>(entry)
        .is_some_and(|class| class == at(multiplayer) || MULTIPLAYER.class() == Some(class))
}

fn dropped(entry: u64) -> bool {
    mem::read::<u64>(entry).is_some_and(|class| tree().drop.iter().any(|&drop| class == at(drop)))
}

pub fn setup() -> Option<u64> {
    let tree = context().build.tree.as_ref()?;
    let TreeHook::Fill(slot) = tree.hook else {
        return None;
    };
    let root_fill = mem::read::<u64>(at(tree.root) + u64::from(slot))?;
    let fill = mem::read::<u64>(at(tree.custom_game) + u64::from(slot))?;
    let code = |address: u64| address > context().base + 0x1000 && in_image(address);
    if !code(root_fill) || !code(fill) {
        return None;
    }
    CUSTOM_GAME.wrap(at(tree.custom_game), slot, custom_game_fill)?;
    Some(root_fill)
}

unsafe extern "system" fn custom_game_fill(this: u64, a: u64, b: u64, c: u64) -> u64 {
    let result = CUSTOM_GAME.call(this, a, b, c);
    quiet(|| {
        drop_walk(this, 0, &mut pairs());
        if tree().local_portal.is_some() {
            apply(true);
        }
    });
    result
}

unsafe extern "system" fn local_fill(this: u64, a: u64, b: u64, c: u64) -> u64 {
    let result = LOCAL.call(this, a, b, c);
    quiet(|| {
        let mut pairs = pairs();
        for index in 0..pairs.locals.len() {
            let (custom_game, local) = pairs.locals[index];
            let first = || list(custom_game).and_then(|(slots, _)| mem::read::<u64>(slots));
            if local == this
                && mem::readable(custom_game, 0x80)
                && is_custom_game(custom_game)
                && first() == Some(this)
            {
                take(custom_game, this, &mut pairs);
            }
        }
    });
    result
}

unsafe extern "system" fn multiplayer_fill(this: u64, a: u64, b: u64, c: u64) -> u64 {
    let result = MULTIPLAYER.call(this, a, b, c);
    quiet(|| {
        let mut pairs = pairs();
        for index in 0..pairs.multiplayers.len() {
            let (root, multiplayer) = pairs.multiplayers[index];
            if multiplayer == this
                && mem::readable(root, 0x80)
                && multiplayer_swap(root, this, &mut pairs) == Some(true)
            {
                pairs.multiplayers[index] = (0, 0);
            }
        }
    });
    result
}

fn take(custom_game: u64, local: u64, pairs: &mut Pairs) -> bool {
    let kids = u64::from(tree().kids);
    let Some((slots, len)) = list(local) else {
        return false;
    };
    if len == 0 || len > 8 || !mem::readable(slots, 8 * u64::from(len)) {
        return false;
    }
    let Some(count) = mem::read::<u64>(local + kids + 8) else {
        return false;
    };
    mem::write(custom_game + kids, slots);
    mem::write(custom_game + kids + 8, count);
    mute(local);
    for pair in &mut pairs.locals {
        if pair.0 == custom_game {
            *pair = (0, 0);
        }
    }
    true
}

fn custom_game_local(custom_game: u64, local: u64, pairs: &mut Pairs) {
    if !mem::readable(local, 0x80) || take(custom_game, local, pairs) {
        return;
    }
    let index = pairs
        .locals
        .iter()
        .rposition(|pair| pair.0 == custom_game)
        .unwrap_or_else(|| {
            let next = pairs.next_local;
            pairs.next_local = (next + 1) % pairs.locals.len();
            next
        });
    pairs.locals[index] = (custom_game, local);
    let TreeHook::Fill(slot) = tree().hook else {
        return;
    };
    let (Some(_), Some(class)) = (CUSTOM_GAME.class(), mem::read::<u64>(local)) else {
        return;
    };
    if LOCAL.class().is_none() && class > context().base && in_image(class) {
        LOCAL_CLASS.store(class, Ordering::Relaxed);
        if LOCAL.wrap(class, slot, local_fill).is_none() {
            return;
        }
    }
    if let Some(copy) = LOCAL.class() {
        if class == LOCAL_CLASS.load(Ordering::Relaxed) {
            mem::write(local, copy);
        }
    }
}

fn multiplayer_swap(root: u64, multiplayer: u64, pairs: &mut Pairs) -> Option<bool> {
    let (kids, count) = list(multiplayer)?;
    let (slots, len) = list(root)?;
    for kid in 0..u64::from(count.min(16)) {
        let Some(entry) = mem::read::<u64>(kids + 8 * kid) else {
            break;
        };
        if !is_custom_game(entry) {
            continue;
        }
        for slot in 0..u64::from(len.min(16)) {
            let Some(held) = mem::read::<u64>(slots + 8 * slot) else {
                break;
            };
            if held == multiplayer {
                mem::write(slots + 8 * slot, entry);
                mute_tree(multiplayer, entry, 0);
                background(multiplayer, entry);
                drop_walk(entry, 1, pairs);
                return Some(true);
            }
        }
    }
    Some(false)
}

fn background(multiplayer: u64, custom_game: u64) {
    let Some(portal) = tree().portal else {
        return;
    };
    let image = |entry: u64| {
        let slot = mem::pointer(entry + u64::from(portal))? + 0x28;
        Some((slot, mem::pointer(slot)?))
    };
    let (Some((_, name)), Some((slot, empty))) = (image(multiplayer), image(custom_game)) else {
        return;
    };
    if mem::read::<u64>(name + 0x10).unwrap_or(0) == 0 || mem::read::<u64>(empty + 0x10) != Some(0)
    {
        return;
    }
    let Some(count) = mem::read::<u64>(name + 8) else {
        return;
    };
    if mem::swap(name + 8, count, count + 1) == Some(true) {
        mem::swap(slot, empty, name);
    }
}

fn multiplayer_watch(root: u64, multiplayer: u64, pairs: &mut Pairs) {
    let tree = tree();
    let (TreeHook::Fill(slot), Some(_), Some(class)) =
        (&tree.hook, CUSTOM_GAME.class(), tree.multiplayer)
    else {
        return;
    };
    let index = pairs
        .multiplayers
        .iter()
        .rposition(|pair| pair.1 == multiplayer)
        .unwrap_or_else(|| {
            let next = pairs.next_multiplayer;
            pairs.next_multiplayer = (next + 1) % pairs.multiplayers.len();
            next
        });
    pairs.multiplayers[index] = (root, multiplayer);
    if MULTIPLAYER.class().is_none()
        && MULTIPLAYER
            .wrap(at(class), *slot, multiplayer_fill)
            .is_none()
    {
        return;
    }
    if let Some(copy) = MULTIPLAYER.class() {
        if mem::read::<u64>(multiplayer) == Some(at(class)) {
            mem::write(multiplayer, copy);
        }
    }
}

fn local_for_custom_game(root: u64) {
    let Some(portal) = tree().local_portal.map(u64::from) else {
        return;
    };
    let Some((slots, len)) = list(root) else {
        return;
    };
    for slot in (0..u64::from(len.min(16))).map(|index| slots + 8 * index) {
        let Some(custom_game) = mem::read::<u64>(slot) else {
            return;
        };
        if !mem::readable(custom_game, 0x80) || !is_custom_game(custom_game) {
            continue;
        }
        let Some((kids, 1)) = list(custom_game) else {
            return;
        };
        let (Some(local), Some(shown)) =
            (mem::read::<u64>(kids), mem::pointer(custom_game + portal))
        else {
            return;
        };
        if mem::readable(local, 0x80) {
            mem::write(local + portal, shown);
            mem::write(slot, local);
        }
        return;
    }
}

fn drop_walk(node: u64, depth: u32, pairs: &mut Pairs) {
    if let Some(copy) = CUSTOM_GAME.class() {
        if mem::read::<u64>(node) == Some(at(tree().custom_game)) {
            mem::write(node, copy);
        }
    }
    let Some((mut slots, mut len)) = list(node) else {
        return;
    };
    if len == 0 || len > 32 || !mem::readable(slots, 8 * u64::from(len)) {
        return;
    }
    if is_custom_game(node) {
        let Some(first) = mem::read::<u64>(slots) else {
            return;
        };
        let known = pairs.locals.contains(&(node, first));
        if len == 2 {
            if let Some(second) = mem::read::<u64>(slots + 8) {
                mute_tree(second, 0, 0);
            }
            shorten(node + u64::from(tree().kids), 1);
        }
        if tree().local_portal.is_none() && (len == 2 || len == 1 && known) {
            custom_game_local(node, first, pairs);
            let Some(now) = list(node) else {
                return;
            };
            (slots, len) = now;
        }
    }
    let mut index = 0;
    while index < len {
        let slot = slots + 8 * u64::from(index);
        let Some(entry) = mem::read::<u64>(slot) else {
            break;
        };
        if dropped(entry) {
            mute_tree(entry, 0, 0);
            remove::<u64>(node + u64::from(tree().kids), index);
            if let Some(ids) = tree().ids {
                remove::<u32>(node + u64::from(ids), index);
            }
            len -= 1;
            continue;
        }
        let class = mem::read::<u64>(entry);
        if depth < 3
            && mem::readable(entry, 0x80)
            && class.is_some_and(|class| class > context().base && in_image(class))
        {
            drop_walk(entry, depth + 1, pairs);
        }
        index += 1;
    }
}

unsafe extern "system" fn no_notice(_: u64) -> u64 {
    0
}

fn mute(entry: u64) {
    let Some(notice) = tree().notice else {
        return;
    };
    let Some(table) = mem::read::<u64>(entry + 8) else {
        return;
    };
    if mem::read::<u64>(table + 8) != Some(at(notice)) {
        return;
    }
    let mut muted = MUTED.lock().unwrap_or_else(PoisonError::into_inner);
    let copy = match muted.iter().find(|pair| pair.0 == table) {
        Some(&(_, copy)) => copy,
        None => {
            let Some(copy) = mem::class_copy(table) else {
                return;
            };
            mem::write(copy + 8, no_notice as *const () as u64);
            if let Some(free) = muted.iter_mut().find(|pair| pair.0 == 0) {
                *free = (table, copy);
            }
            copy
        }
    };
    mem::write(entry + 8, copy);
}

fn mute_tree(entry: u64, keep: u64, depth: u32) {
    if entry == keep || !mem::readable(entry, 0x80) {
        return;
    }
    mute(entry);
    let Some((slots, len)) = list(entry) else {
        return;
    };
    if depth >= 3 || len > 32 || !mem::readable(slots, 8 * u64::from(len)) {
        return;
    }
    for index in 0..u64::from(len) {
        if let Some(kid) = mem::read::<u64>(slots + 8 * index) {
            mute_tree(kid, keep, depth + 1);
        }
    }
}

fn mark_tree(node: u64, depth: u32) {
    let Some((slots, len)) = list(node) else {
        return;
    };
    if len == 0 || len > 32 || !mem::readable(slots, 8 * u64::from(len)) {
        return;
    }
    for index in 0..u64::from(len) {
        let Some(entry) = mem::read::<u64>(slots + 8 * index) else {
            return;
        };
        if !mem::readable(entry, 0x80) || hunt::mark(entry) {
            continue;
        }
        let class = mem::read::<u64>(entry);
        if depth < 3 && class.is_some_and(|class| class > context().base && in_image(class)) {
            mark_tree(entry, depth + 1);
        }
    }
}

fn edit_root(root: u64, pairs: &mut Pairs) {
    if tree().multiplayer.is_some() {
        if let Some((slots, len)) = list(root) {
            for slot in 0..u64::from(len.min(16)) {
                let Some(entry) = mem::read::<u64>(slots + 8 * slot) else {
                    break;
                };
                if !mem::readable(entry, 0x80) || !is_multiplayer(entry) {
                    continue;
                }
                if multiplayer_swap(root, entry, pairs) != Some(true) {
                    multiplayer_watch(root, entry, pairs);
                }
            }
        }
    }
    drop_walk(root, 0, pairs);
    local_for_custom_game(root);
    if hunt::ready() {
        mark_tree(root, 0);
    }
}

fn learn(root: u64) {
    if ROOTS
        .iter()
        .all(|slot| slot.load(Ordering::Relaxed) != root)
    {
        let next = NEXT_ROOT.fetch_add(1, Ordering::Relaxed) as usize % ROOTS.len();
        ROOTS[next].store(root, Ordering::Relaxed);
    }
}

pub fn apply(now: bool) {
    let Some(tree) = &context().build.tree else {
        return;
    };
    let ticks = ticks();
    let pace = match menu_since() {
        Some(up) if up > SETTLED_MS => LATE_MS,
        _ => EARLY_MS,
    };
    if !now && ticks.wrapping_sub(SCANNED.load(Ordering::Relaxed)) < pace {
        return;
    }
    SCANNED.store(ticks, Ordering::Relaxed);
    if now {
        let mut found = 0;
        mem::objects(at(tree.root), at(tree.root), |object, _| {
            if found < 8 {
                learn(object);
                found += 1;
            }
        });
    }
    let mut pairs = pairs();
    for slot in &ROOTS {
        let root = slot.load(Ordering::Relaxed);
        if root != 0 && mem::read::<u64>(root) == Some(at(tree.root)) {
            edit_root(root, &mut pairs);
        }
    }
}

pub fn built(object: u64) {
    let tree = tree();
    if mem::readable(object, 0x80) && mem::read::<u64>(object) == Some(at(tree.root)) {
        learn(object);
        edit_root(object, &mut pairs());
    } else {
        apply(true);
    }
    if matches!(tree.hook, TreeHook::Builder(_)) {
        menu_up();
    }
}
