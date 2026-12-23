use std::collections::VecDeque;

use super::element::{near, Element, DRAWN_Y, SCALE_Y};
use super::topbar::shown;
use super::{mem, pages, ticks};

const WAIT_MS: u32 = 10_000;

#[derive(Clone, Copy)]
struct Page {
    component: u64,
    class: u64,
    root: Element,
    root_class: u64,
    since: u32,
}

#[derive(Clone, Copy)]
struct Menu {
    page: Page,
    list: Element,
    list_class: u64,
    parent: Element,
    panel: Option<(Element, f32)>,
    hidden: [Option<Element>; 3],
}

#[derive(Default)]
pub struct Gear {
    waiting: [Option<Page>; 4],
    menus: [Option<Menu>; 2],
}

fn has_text(element: Element, depth: u32) -> bool {
    let Some(kids) = element.kids() else {
        return false;
    };
    kids.iter().any(|&kid| {
        kid.visible() == Some(true)
            && (kid
                .label()
                .is_some_and(|text| text.bytes().iter().any(|&byte| byte != b' '))
                || depth > 1 && has_text(kid, depth - 1))
    })
}

fn is_menu(list: Element, entries: &[Element]) -> bool {
    let pages = pages();
    let named = |name| {
        entries
            .iter()
            .any(|entry| entry.named(3, &[name]).is_some())
    };
    list.is(pages.container)
        && (3..=6).contains(&entries.len())
        && entries.iter().all(|entry| entry.is(pages.element))
        && named("OPTIONS")
        && named("QUIT TO DESKTOP")
}

fn find(root: Element) -> Option<[Element; 3]> {
    let mut queue = VecDeque::from([([root; 3], 0)]);
    let mut seen = 0;
    while let Some(([element, parent, above], depth)) = queue.pop_front() {
        seen += 1;
        if seen > 200 {
            break;
        }
        let Some(kids) = element.kids() else {
            continue;
        };
        if is_menu(element, &kids) {
            return Some([element, parent, above]);
        }
        if depth < 3 {
            queue.extend(kids.iter().map(|&kid| ([kid, element, parent], depth + 1)));
        }
    }
    None
}

fn panel(list: Element, parent: Element, above: Element) -> Option<(Element, f32)> {
    for (holder, around, inner) in [(list, parent, 0.0), (parent, above, list.y()?)] {
        let (x, y) = (holder.x()?, holder.y()?);
        for &kid in around.kids()?.iter() {
            let pad = y - kid.y()?;
            if kid != holder
                && kid.width() == Some(4.0)
                && kid.height() == Some(4.0)
                && pad > 0.0
                && pad < 40.0
                && near(x - kid.x()?, pad)
            {
                return Some((kid, pad + inner));
            }
        }
    }
    None
}

impl Menu {
    fn new(page: Page) -> Option<Self> {
        let [list, parent, above] = find(page.root)?;
        Some(Self {
            page,
            list,
            list_class: list.class()?,
            parent,
            panel: panel(list, parent, above),
            hidden: [None; 3],
        })
    }

    fn apply(&mut self) -> Option<()> {
        let entries = self.list.kids()?;
        let first = entries.first()?.y()?;
        let spacing = entries.get(1)?.y()? - first;
        let mut text = [false; 64];
        for (index, &entry) in entries.iter().enumerate() {
            text[index] = has_text(entry, 2);
        }
        if spacing <= 0.0 || text.iter().filter(|&&text| text).count() < 2 {
            return None;
        }
        for slot in &mut self.hidden {
            if slot.is_some_and(|entry| !entries.contains(&entry)) {
                *slot = None;
            }
        }
        let (mut place, mut bar) = (first, f32::MAX);
        for (index, &entry) in entries.iter().enumerate() {
            let ours = self.hidden.contains(&Some(entry));
            if index > 0 && !text[index] {
                if entry.visible()? {
                    entry.set_visible(false)?;
                    if let Some(slot) = self.hidden.iter_mut().find(|slot| slot.is_none() && !ours)
                    {
                        *slot = Some(entry);
                    }
                }
                continue;
            }
            if ours {
                entry.set_visible(true)?;
                for slot in &mut self.hidden {
                    if *slot == Some(entry) {
                        *slot = None;
                    }
                }
            }
            if !entry.visible()? {
                continue;
            }
            if !near(entry.y()?, place) {
                entry.move_y(place)?;
            }
            bar = bar.min(entry.height()?);
            place += spacing;
        }
        self.crossplay(self.list.y()? + place - spacing);
        let (panel, top) = self.panel?;
        let bar = bar.min(spacing - top / 2.0);
        let scale = (2.0 * top + place - spacing - first + bar) / panel.height()?;
        if !near(panel.float(SCALE_Y)?, scale) {
            panel.set_float(SCALE_Y, scale)?;
            panel.set_float(DRAWN_Y, scale)?;
            panel.dirty(0x3E);
        }
        Some(())
    }

    fn crossplay(&self, below: f32) -> Option<()> {
        let kids = self.parent.kids()?;
        let tagged = |kid: &Element| {
            kid.first_label(1)
                .is_some_and(|text| text.bytes().starts_with(b"Crossplay"))
        };
        if !kids.iter().any(tagged) {
            return Some(());
        }
        for &kid in kids.iter() {
            if kid != self.list && kid.y()? > below && kid.visible()? {
                kid.set_visible(false)?;
            }
        }
        Some(())
    }
}

impl Gear {
    pub fn wait(&mut self, component: u64, root: Element) {
        if root.named(4, &["Data Center"]).is_none() {
            return;
        }
        let (Some(class), Some(root_class)) = (mem::read::<u64>(component), root.class()) else {
            return;
        };
        let page = Page {
            component,
            class,
            root,
            root_class,
            since: ticks(),
        };
        if let Some(slot) = self
            .waiting
            .iter_mut()
            .min_by_key(|slot| slot.map_or(0, |old| old.since))
        {
            *slot = Some(page);
        }
    }

    pub fn frame(&mut self, component: u64) {
        for slot in &mut self.waiting {
            let Some(page) = slot.filter(|page| page.component == component) else {
                continue;
            };
            if ticks().wrapping_sub(page.since) >= WAIT_MS
                || page.root.class() != Some(page.root_class)
            {
                *slot = None;
                continue;
            }
            let Some(menu) = Menu::new(page) else {
                continue;
            };
            *slot = None;
            let list = menu.list;
            let free = self.menus.iter_mut().find(|slot| {
                slot.is_none_or(|old| old.list == list || old.list.class() != Some(old.list_class))
            });
            if let Some(free) = free {
                *free = Some(menu);
            } else {
                self.menus[0] = self.menus[1];
                self.menus[1] = Some(menu);
            }
        }
        for slot in &mut self.menus {
            let Some(menu) = slot
                .as_mut()
                .filter(|menu| menu.page.component == component)
            else {
                continue;
            };
            if menu.list.class() != Some(menu.list_class) {
                *slot = None;
            } else if shown(menu.page.component, menu.page.class) {
                menu.apply();
            }
        }
    }
}
