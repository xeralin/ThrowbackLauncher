use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use super::builds::Flash;
use super::{at, context, events, hunt, mem, menu_up, quiet, watermark};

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
const FLAGS: u64 = 0x1B4;
const SHOWN: u32 = 0x10;
const DIRTY: u32 = 9;
const RECOLOR: u32 = 2;
const CHANGED: u32 = 1;
const DRAW: u64 = 0x18;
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
const DEPTH: usize = 16;
const FIRST_PASS: u32 = 4096;
const HOME: usize = 0;
const SEASON: usize = 1;
const GEAR_MENU: usize = 2;
const PAGE_LIST: usize = 3;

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

static WATCHED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static CHECKED: AtomicU32 = AtomicU32::new(0);

type Draw = unsafe extern "system" fn(u64, u64, u64, u64) -> u64;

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

    fn lineage(self, most: usize) -> impl Iterator<Item = Name> {
        core::iter::successors(Some(self), |node| {
            let parent = node.link(PARENT);
            parent.live().then_some(parent)
        })
        .take(most)
        .filter_map(Node::name)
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
    let widgets = (list.link(CHILD).live() && page.live())
        .then(|| page.child("widgetContainer"))
        .flatten()?;
    let inner = widgets.link(CHILD);
    let sort = inner
        .live()
        .then(|| inner.child("sortContainer"))
        .flatten()?;
    if sort.children(8).count() == 2 && widgets.y()? != AWAY {
        widgets.away();
    }
    Some(())
}

fn type_switched() -> bool {
    context().build.tree.is_some()
}

fn recolor(parent: Node, node: Node) -> Option<()> {
    let accent = context().accent?;
    let tint = mem::read::<[u32; 3]>(node.0 + TINT)?;
    let menu = || {
        let mut names = parent.lineage(DEPTH);
        names.any(|name| MENUS.iter().any(|menu| name.is(menu)))
    };
    let color = match tint {
        CYAN if parent.lineage(2).any(|name| name.tab().is_some()) => fixed(accent.secondary),
        GEAR => fixed(accent.primary),
        SOLID if menu() => solid(accent.primary),
        _ if BLUES.contains(&tint) && menu() => fixed(accent.primary),
        _ => return None,
    };
    mem::write(node.0 + TINT, color);
    mem::set(node.0 + TRANSFORM, RECOLOR);
    Some(())
}

fn watch(kind: usize, parent: Node) {
    WATCHED[kind].store(parent.0, Ordering::Relaxed);
}

fn keep(parent: Node, above: &Name, node: Node) {
    recolor(parent, node);
    let name = node.name().unwrap_or_default();
    if name.is("listBg") && above.is("optionsOverlay") {
        watch(GEAR_MENU, parent);
        node.fit();
        return;
    }
    if name.is("ui_container") && above.is("pageList") {
        if type_switched() {
            watch(PAGE_LIST, parent);
            type_switch(node);
        }
        return;
    }
    let tile = TILES.iter().any(|tile| name.is(tile));
    if tile {
        watch(HOME, parent);
        menu_up();
    }
    let season = name.is("seasonLabelMc");
    if season {
        watch(SEASON, parent);
    }
    let tab = above.is("tabContainer")
        && name
            .tab()
            .is_some_and(|index| flash().tabs_off >> index & 1 == 1);
    let off = OFF
        .iter()
        .any(|(wanted, parent)| name.is(wanted) && above.is(parent))
        || season && events::art();
    let away = (tab || off) && node.y() != Some(AWAY);
    if away {
        mem::write(node.0 + Y, AWAY);
    }
    if off || tile {
        mem::clear(node.0 + FLAGS, SHOWN);
    }
    if away || off || tile {
        mem::set(node.0 + FLAGS, DIRTY);
    }
}

fn first_pass() -> bool {
    let checked = CHECKED.load(Ordering::Relaxed);
    if checked < FIRST_PASS {
        CHECKED.store(checked + 1, Ordering::Relaxed);
    }
    checked < FIRST_PASS
}

fn check(parent: Node) {
    let watched = WATCHED
        .iter()
        .position(|watched| watched.load(Ordering::Relaxed) == parent.0);
    hunt::drawn(watched == Some(HOME));
    let every = watched.is_some() || first_pass();
    let mut above = None;
    for child in parent.children(256) {
        let flags = mem::read::<u32>(child.0 + FLAGS).unwrap_or(0);
        let changed = || {
            flags & CHANGED != 0
                || mem::read::<u32>(child.0 + TRANSFORM).is_some_and(|held| held != 0)
        };
        if flags & SHOWN != 0 && (every || changed()) {
            let above = above.get_or_insert_with(|| parent.name().unwrap_or_default());
            keep(parent, above, child);
        }
    }
}

unsafe extern "system" fn draw(node: u64, a: u64, b: u64, c: u64) -> u64 {
    quiet(|| {
        check(Node(node));
        watermark::drawn();
    });
    let original: Draw = core::mem::transmute(at(flash().draw) as usize);
    original(node, a, b, c)
}

pub fn hook() -> bool {
    context().build.flash.as_ref().is_none_or(|flash| {
        mem::replace(
            at(flash.node) + DRAW,
            at(flash.draw),
            draw as *const () as u64,
        )
    })
}
