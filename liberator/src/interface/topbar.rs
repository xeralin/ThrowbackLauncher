use super::element::{near, Element, WIDTH};
use super::{mem, pages, ticks};

const WAIT_MS: u32 = 10_000;
const BAR_HEIGHT: f32 = 72.0;
const BAR_LAYOUT: u64 = 0x5439158830;
const CORNER_LAYOUTS: [u64; 4] = [0x54dcea0445, 0x54dce9c243, 0x5d13ad3b76, 0x5d13ad3b79];

#[derive(Default)]
pub struct TopBar {
    pub component: u64,
    class: u64,
    tabs: Option<Tabs>,
    groups: [Option<(Element, u64)>; 8],
    since: u32,
    corner: [Option<Corner>; 8],
    waiting: [Option<Waiting>; 8],
}

#[derive(Clone, Copy)]
struct Corner {
    component: u64,
    element: Element,
    class: u64,
}

#[derive(Clone, Copy)]
struct Waiting {
    component: u64,
    class: u64,
    root: Element,
    root_class: u64,
    since: u32,
}

pub fn shown(component: u64, class: u64) -> bool {
    let pages = pages();
    mem::read::<u64>(component) == Some(class)
        && mem::read::<u32>(component + u64::from(pages.state))
            .is_some_and(|state| state == pages.built || state == pages.built + 1)
}

fn layout(component: u64) -> Option<u64> {
    let at = pages().layout?;
    mem::read(component + u64::from(at))
}

fn in_bar(y: f32) -> bool {
    y > -1.0 && y < BAR_HEIGHT
}

fn at_top(kid: Element, left: f32) -> Option<bool> {
    let (x, y) = (kid.x()?, kid.y()?);
    Some(in_bar(y) && x >= left && x < 1840.0 && kid.visible()?)
}

struct Tabs {
    bar: Element,
    locker: Option<Element>,
    watch: Option<Element>,
    hidden: Vec<Element>,
}

impl TopBar {
    pub fn is_tab_group(kids: &[Element]) -> bool {
        let tab = pages().tab_button;
        kids.iter().filter(|kid| kid.is(tab)).count() >= 3
    }

    pub fn is_tabs(kids: &[Element]) -> bool {
        let tab = pages().tab_button;
        Self::is_tab_group(kids)
            && kids.iter().filter(|kid| kid.is(tab)).any(|kid| {
                kid.first_label(3)
                    .is_some_and(|text| text.is("WATCH") || text.is("CAREER"))
            })
    }

    pub fn is_bar(component: u64) -> bool {
        layout(component) == Some(BAR_LAYOUT)
    }

    pub fn bar(&mut self, component: u64) {
        self.component = component;
        self.class = mem::read(component).unwrap_or(0);
        self.tabs = None;
        self.groups = [None; 8];
        self.since = ticks();
    }

    pub fn wait_for_labels(&mut self, group: Element) {
        let free = self.groups.iter_mut().find(|slot| slot.is_none());
        if let (Some(slot), Some(class)) = (free, group.class()) {
            *slot = Some((group, class));
        }
    }

    pub fn frame(&mut self, component: u64, state: u32) {
        if component == self.component {
            if state == pages().built + 1 {
                self.tabs_frame();
            }
            self.labels_frame();
        }
        self.corner_frame(component);
    }

    fn labels_frame(&mut self) {
        if self.groups.iter().all(Option::is_none) {
            return;
        }
        if ticks().wrapping_sub(self.since) >= WAIT_MS || !shown(self.component, self.class) {
            self.groups = [None; 8];
            return;
        }
        for index in 0..self.groups.len() {
            let Some((group, class)) = self.groups[index] else {
                continue;
            };
            let Some(kids) = (group.class() == Some(class))
                .then(|| group.kids())
                .flatten()
            else {
                self.groups[index] = None;
                continue;
            };
            if Self::is_tabs(&kids) {
                self.tabs(self.component, group, &kids);
                return;
            }
        }
    }

    pub fn tabs(&mut self, component: u64, bar: Element, kids: &[Element]) {
        self.component = component;
        self.class = mem::read(component).unwrap_or(0);
        self.groups = [None; 8];
        let (mut locker, mut watch, mut hidden) = (None, None, Vec::new());
        for &kid in kids.iter().filter(|kid| kid.is(pages().tab_button)) {
            let Some(text) = kid.first_label(3) else {
                continue;
            };
            if text.is("LOCKER") {
                locker = Some(kid);
            }
            if text.is("WATCH") || text.is("CAREER") {
                watch = Some(kid);
            }
            if (text.is("LOCKER") || text.is("BATTLE PASS") || text.is("SHOP")) && hidden.len() < 3
            {
                hidden.push(kid);
            }
        }
        if hidden.is_empty() {
            return;
        }
        for tab in &hidden {
            tab.set_visible(false);
            tab.set_float(WIDTH, 0.0);
        }
        if let (Some(place), Some(at)) = (locker.and_then(Element::x), watch.and_then(Element::x)) {
            if !near(at, place) {
                watch.and_then(|watch| watch.move_x(place));
            }
        }
        self.tabs = Some(Tabs {
            bar,
            locker,
            watch,
            hidden,
        });
    }

    fn tabs_frame(&self) -> Option<()> {
        let tabs = self.tabs.as_ref()?;
        let pages = pages();
        if !tabs.bar.is(pages.container) {
            return None;
        }
        for tab in &tabs.hidden {
            if !tab.is(pages.tab_button) {
                return None;
            }
            if tab.visible()? {
                tab.set_visible(false)?;
            }
            if tab.width()? != 0.0 {
                tab.set_float(WIDTH, 0.0)?;
            }
        }
        let (locker, watch) = (tabs.locker?, tabs.watch?);
        if !watch.is(pages.tab_button) || !locker.is(pages.tab_button) {
            return None;
        }
        let place = locker.x()?;
        if place > 1.0 && !near(watch.x()?, place) {
            watch.move_x(place)?;
        }
        Some(())
    }

    fn menu_on(&self) -> bool {
        self.component == 0 || shown(self.component, self.class)
    }

    fn track(&mut self, component: u64, element: Element) {
        let free = self.corner.iter_mut().find(|slot| {
            slot.is_none_or(|old| old.element == element || old.element.class() != Some(old.class))
        });
        if let (Some(slot), Some(class)) = (free, element.class()) {
            *slot = Some(Corner {
                component,
                element,
                class,
            });
        }
    }

    pub fn corner(&mut self, component: u64, root: Element) -> Option<()> {
        let kids = root.kids()?;
        if kids.len() > 6 {
            return Some(());
        }
        if self.menu_on() || layout(component).is_some_and(|id| CORNER_LAYOUTS.contains(&id)) {
            return self.hide_corner(component, root, &kids);
        }
        if kids.iter().any(|&kid| at_top(kid, 900.0) == Some(true)) {
            let wait = Waiting {
                component,
                class: mem::read(component)?,
                root,
                root_class: root.class()?,
                since: ticks(),
            };
            let oldest = self
                .waiting
                .iter_mut()
                .min_by_key(|slot| slot.map_or(0, |old| old.since));
            if let Some(slot) = oldest {
                *slot = Some(wait);
            }
        }
        Some(())
    }

    fn hide_corner(&mut self, component: u64, root: Element, kids: &[Element]) -> Option<()> {
        let tab_bar = || root.named(6, &["OPERATORS"]).is_some();
        let mut beside_tabs = false;
        for &kid in kids {
            if at_top(kid, 900.0)? && kid.x()? < 1050.0 {
                beside_tabs = tab_bar();
                break;
            }
        }
        let left = if beside_tabs { 1050.0 } else { 900.0 };
        let mut hidden = 0;
        for &kid in kids {
            if at_top(kid, left)? {
                kid.set_visible(false)?;
                self.track(component, kid);
                hidden += 1;
            }
        }
        if hidden > 0 && !tab_bar() {
            for &kid in kids {
                let (x, y) = (kid.x()?, kid.y()?);
                let band = x >= left && in_bar(y);
                let in_corner = near(x, 0.0) && near(y, 0.0) || band;
                let count = kid.kids()?.len();
                if in_corner && count >= 4 || band && count == 0 {
                    kid.set_visible(false)?;
                    self.track(component, kid);
                }
            }
        }
        Some(())
    }

    fn corner_frame(&mut self, component: u64) {
        let waits = |wait: &Option<Waiting>| wait.is_some_and(|wait| wait.component == component);
        let holds = |held: &Option<Corner>| held.is_some_and(|held| held.component == component);
        if !(self.waiting.iter().any(waits) || self.corner.iter().any(holds)) || !self.menu_on() {
            return;
        }
        for index in 0..self.waiting.len() {
            let Some(wait) = self.waiting[index].take_if(|wait| wait.component == component) else {
                continue;
            };
            let fresh = ticks().wrapping_sub(wait.since) < WAIT_MS;
            if fresh
                && shown(wait.component, wait.class)
                && wait.root.class() == Some(wait.root_class)
            {
                if let Some(kids) = wait.root.kids() {
                    self.hide_corner(component, wait.root, &kids);
                }
            }
        }
        for slot in self.corner.iter_mut().filter(|slot| holds(slot)) {
            let Some(Corner { element, class, .. }) = *slot else {
                continue;
            };
            if element.class() != Some(class) {
                *slot = None;
                continue;
            }
            if element.visible() == Some(true) {
                element.set_visible(false);
            }
            if let Some(x) = element.x().filter(|&x| x < 9000.0) {
                element.move_x(x + 20000.0);
            }
        }
    }
}
