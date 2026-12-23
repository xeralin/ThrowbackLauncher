use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::System::Threading::Sleep;

use super::builds::{Flash, Start};
use super::{at, context, events, mem, ticks};

const AWAY: f32 = 400_000.0;
const PANEL_BASE: f32 = 80.0;
const PARENT: u64 = 0x10;
const NEXT: u64 = 0x18;
const CHILD: u64 = 0x20;
const NAME: u64 = 0x90;
const Y: u64 = 0xD8;
const SCALE_Y: u64 = 0xD0;
const TRANSFORM: u64 = 0xB8;
const TINT: u64 = 0x104;
const SCRIPT: u64 = 0x38;
const DISPLAY: u64 = 0x80;
const FLAGS: u64 = 0x1B4;
const SHOWN: u32 = 0x10;
const DIRTY: u32 = 9;
const RECOLOR: u32 = 2;
const CYAN: [u32; 3] = [0, 0x100, 0xE6];
const BLUES: [[u32; 3]; 2] = [[0x36, 0xA9, 0xE1], [0x36, 0xA8, 0xE0]];
const GEAR: [u32; 3] = [0x33, 0xA9, 0xE1];
const SOLID: [u32; 3] = [0x36_0000, 0xA9_0000, 0xE1_0000];
const MENUS: [&str; 18] = [
    "hubCtner",
    "pageList",
    "breadCrumbCtner",
    "mcBreadcrumbs",
    "mcBreadcrumbsContainer",
    "tabContainer",
    "navBarMc",
    "messageBox",
    "optionsOverlay",
    "ui_optionContainer",
    "subControl",
    "messaging",
    "header",
    "DynamicPlayTile",
    "PlayModesTile",
    "selectionCtner",
    "voteList",
    "loadoutCtner",
];
const FAST_MS: u32 = 300;
const DEPTH: u32 = 16;
const NODES: u32 = 20_000;

pub const TILES: [&str; 8] = [
    "NewsTile",
    "LootBagsTile",
    "BoostersTile",
    "ChallengesTile",
    "UbiClubTile",
    "HubNotificationsTile",
    "BattlePassTile",
    "HubEventButton",
];
const OFF: [(&str, &str); 16] = [
    ("friendstoggle", "friendCtner"),
    ("__id0_", "friendCtner"),
    ("uplay", "root1"),
    ("offlineTxt", "friendCtner"),
    ("offlineIcon", "friendCtner"),
    ("clearanceBackground", "friendCtner"),
    ("clearence", "friendCtner"),
    ("rankIcon", "friendCtner"),
    ("walletContainer", "header"),
    ("friendstoggle", "header"),
    ("offlineTxt", "header"),
    ("offlineIcon", "header"),
    ("clearanceProgressBar", "header"),
    ("partyBtnOver", "header"),
    ("instance8", "header"),
    ("dataCenterContainer", "optionsOverlay"),
];

static TILES_UP: AtomicU32 = AtomicU32::new(0);

fn flash() -> &'static Flash {
    context().build.flash.as_ref().unwrap()
}

#[derive(Default)]
struct Name {
    bytes: [u8; 24],
    len: usize,
}

impl Name {
    fn is(&self, name: &str) -> bool {
        self.bytes[..self.len] == *name.as_bytes()
    }

    fn tab(&self) -> Option<usize> {
        let digit = self.bytes[3];
        let tab = self.len == 4 && self.bytes.starts_with(b"Tab") && (b'0'..=b'7').contains(&digit);
        tab.then(|| usize::from(digit - b'0'))
    }
}

#[derive(Clone, Copy)]
struct Node(u64);

impl Node {
    fn live(self) -> bool {
        mem::plausible(self.0) && mem::read::<u64>(self.0) == Some(at(flash().node))
    }

    fn link(self, offset: u64) -> Node {
        Node(mem::read(self.0 + offset).unwrap_or(0))
    }

    fn name(self) -> Option<Name> {
        let string = mem::pointer(self.0 + NAME)?;
        if mem::read::<u64>(string)? != at(flash().string) {
            return None;
        }
        let buffer = mem::read::<u64>(string + 0x10)?;
        let len = mem::read::<u32>(string + 0x20)? as usize;
        let mut bytes = [0; 24];
        let read = mem::plausible(buffer & !7)
            && len <= bytes.len()
            && mem::copy(buffer, &mut bytes[..len]);
        read.then_some(Name { bytes, len })
    }

    fn named(self, name: &str) -> bool {
        self.name().is_some_and(|own| own.is(name))
    }

    fn children(self, most: usize) -> impl Iterator<Item = Node> {
        let mut next = self.link(CHILD);
        core::iter::from_fn(move || {
            let child = next;
            (child.0 != 0 && child.live()).then(|| {
                next = child.link(NEXT);
                child
            })
        })
        .take(most)
    }

    fn child(self, name: &str) -> Option<Node> {
        self.children(40).find(|child| child.named(name))
    }

    fn y(self) -> Option<f32> {
        mem::read(self.0 + Y)
    }

    fn away(self) {
        mem::write(self.0 + Y, AWAY);
        mem::set(self.0 + FLAGS, DIRTY);
    }

    fn tint(self, from: [u32; 3], to: [u32; 3]) {
        if mem::read::<[u32; 3]>(self.0 + TINT) == Some(from) {
            mem::write(self.0 + TINT, to);
            mem::set(self.0 + TRANSFORM, RECOLOR);
        }
    }

    fn fit(self) -> Option<()> {
        let back = self.child("back")?;
        let list = self.link(PARENT).child("list")?;
        let entries = list.children(1).next()?;
        let (count, low, high) = entries
            .children(8)
            .filter_map(Node::y)
            .fold((0, f32::MAX, f32::MIN), |(count, low, high), y| {
                (count + 1, low.min(y), high.max(y))
            });
        if count < 2 || high <= low {
            return None;
        }
        let spacing = (high - low) / (count - 1) as f32;
        let bottom = list.y()? + entries.y()? + high + spacing;
        let scale = (bottom - self.y()? - back.y()?) / PANEL_BASE;
        if mem::read::<f32>(back.0 + SCALE_Y) != Some(scale) {
            mem::write(back.0 + SCALE_Y, scale);
            mem::set(back.0 + FLAGS, DIRTY);
        }
        Some(())
    }
}

fn fixed(rgb: u32) -> [u32; 3] {
    let [_, red, green, blue] = rgb.to_be_bytes();
    [red, green, blue].map(|channel| (u32::from(channel) * 256 + 127) / 255)
}

fn solid(rgb: u32) -> [u32; 3] {
    let [_, red, green, blue] = rgb.to_be_bytes();
    [red, green, blue].map(|channel| u32::from(channel) << 16)
}

fn type_switch(list: Node) -> Option<()> {
    let page = list.link(PARENT).link(PARENT);
    let widgets = page
        .live()
        .then(|| page.child("widgetContainer"))
        .flatten()?;
    let inner = widgets.link(CHILD);
    let sort = (inner.0 != 0 && inner.live())
        .then(|| inner.child("sortContainer"))
        .flatten()?;
    if sort.children(8).count() == 2 && widgets.y()? != AWAY {
        widgets.away();
    }
    Some(())
}

fn type_switched() -> bool {
    context().build.hunt.as_ref().is_some_and(|hunt| {
        hunt.unlock.is_some()
            && (hunt.lone_wolf.is_some() || matches!(hunt.start, Some(Start::Request { .. })))
    })
}

#[derive(Default)]
struct Walk {
    tiles: u32,
    nodes: u32,
    menu: bool,
}

impl Walk {
    fn below(&mut self, node: Node, name: &Name, depth: u32) {
        for child in node.children(256) {
            self.nodes += 1;
            if self.nodes > NODES {
                return;
            }
            let own = child.name().unwrap_or_default();
            self.keep(child, &own, name);
            if depth < DEPTH {
                let menu = self.menu;
                self.menu |= MENUS.iter().any(|wanted| own.is(wanted));
                self.below(child, &own, depth + 1);
                self.menu = menu;
            }
        }
    }

    fn keep(&mut self, node: Node, name: &Name, above: &Name) {
        if let (Some(_), Some(accent)) = (above.tab(), context().accent) {
            let rgb = fixed(accent.secondary);
            node.tint(CYAN, rgb);
            for child in node.children(8) {
                child.tint(CYAN, rgb);
            }
        }
        if let Some(accent) = context().accent {
            node.tint(GEAR, fixed(accent.primary));
            if self.menu {
                for blue in BLUES {
                    node.tint(blue, fixed(accent.primary));
                }
                node.tint(SOLID, solid(accent.primary));
            }
        }
        if name.is("listBg") && above.is("optionsOverlay") {
            node.fit();
            return;
        }
        let tile = TILES.iter().position(|tile| name.is(tile));
        let tab = above.is("tabContainer")
            && name
                .tab()
                .is_some_and(|index| flash().tabs_off >> index & 1 == 1);
        let off = OFF
            .iter()
            .any(|(wanted, parent)| name.is(wanted) && above.is(parent))
            || name.is("seasonLabelMc") && events::art();
        let list = name.is("ui_container") && above.is("pageList") && node.link(CHILD).live();
        if tile.is_none() && !tab && !off && !list {
            return;
        }
        if list {
            if type_switched() {
                type_switch(node);
            }
            return;
        }
        if let Some(index) = tile {
            self.tiles |= 1 << index;
        }
        let away = tile.is_none() && node.y() != Some(AWAY);
        let hide = (off || tile.is_some())
            && mem::read::<u32>(node.0 + FLAGS).is_some_and(|flags| flags & SHOWN != 0);
        if away || hide {
            if away {
                mem::write(node.0 + Y, AWAY);
            }
            if hide {
                mem::clear(node.0 + FLAGS, SHOWN);
            }
            mem::set(node.0 + FLAGS, DIRTY);
        }
    }
}

fn roots() -> impl Iterator<Item = Node> {
    let objects = at(flash().objects);
    let capacity = mem::read::<u32>(objects + 4).unwrap_or(0).min(1024);
    let slots = mem::read::<u64>(objects + 8).unwrap_or(0);
    (0..u64::from(capacity)).filter_map(move |index| {
        let movie = mem::pointer(slots + 8 * index)?;
        if mem::read::<u64>(movie)? != at(flash().movie) {
            return None;
        }
        let script = mem::pointer(movie + SCRIPT)?;
        mem::pointer(script + DISPLAY).map(Node)
    })
}

pub fn walk() {
    let (mut nodes, mut changed) = (0, 0u32);
    loop {
        let mut walk = Walk::default();
        for root in roots() {
            if let Some(name) = root.name().filter(|name| root.live() && name.is("root1")) {
                walk.below(root, &name, 0);
            }
        }
        TILES_UP.store(walk.tiles, Ordering::Relaxed);
        let now = ticks();
        if walk.nodes != nodes {
            nodes = walk.nodes;
            changed = now;
        }
        let fast = now.wrapping_sub(changed) < FAST_MS;
        unsafe { Sleep(if fast { 1 } else { 8 }) };
    }
}

pub fn tiles() -> usize {
    TILES_UP.load(Ordering::Relaxed).count_ones() as usize
}
