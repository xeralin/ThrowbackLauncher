use std::collections::VecDeque;
use std::sync::{Mutex, TryLockError};

use super::cards::{self, List};
use super::color::{self, Pass};
use super::element::Element;
use super::gear::Gear;
use super::home;
use super::topbar::TopBar;
use super::{context, in_image, mem, menu_up, pages, ticks};

const LATE_MS: u32 = 100;
const GONE_MS: u32 = 3000;

#[derive(Default)]
struct State {
    running: bool,
    colors: Pass,
    last: (u64, u64),
    top_bar: TopBar,
    gear: Gear,
    list: Option<List>,
    late: Vec<Late>,
}

struct Late {
    component: u64,
    root: Element,
    seen: u32,
    walked: u32,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

pub fn after(component: u64) {
    let mut state = match STATE.try_lock() {
        Ok(state) => state,
        Err(TryLockError::Poisoned(state)) => state.into_inner(),
        Err(TryLockError::WouldBlock) => return,
    };
    state.get_or_insert_default().step(component);
}

impl State {
    fn step(&mut self, component: u64) {
        if !self.running {
            self.running = true;
            menu_up();
        }
        let pages = pages();
        let Some(state) = mem::read::<u32>(component + u64::from(pages.state)) else {
            return;
        };
        if let Some(accent) = context().accent {
            if self.colors.due() {
                self.colors.run(accent);
            }
        }
        if component == self.last.0 && state != pages.built {
            self.last = (0, 0);
        }
        if state == pages.built {
            self.built(component);
        } else if state == pages.built + 1 && component == self.top_bar.component {
            self.top_bar.tabs_frame();
        }
        self.top_bar.labels_frame();
        self.gear.frame(component);
        self.late_colors(component);
        if let Some(list) = &self.list {
            list.frame();
        }
        self.top_bar.corner_frame();
    }

    fn late_colors(&mut self, component: u64) {
        let now = ticks();
        self.late
            .retain(|late| now.wrapping_sub(late.seen) < GONE_MS);
        let Some(late) = self
            .late
            .iter_mut()
            .find(|late| late.component == component)
        else {
            return;
        };
        late.seen = now;
        if now.wrapping_sub(late.walked) < LATE_MS || root(component) != Some(late.root) {
            return;
        }
        late.walked = now;
        if let Some(accent) = context().accent {
            color::recolor_late(late.root, accent);
        }
    }

    fn built(&mut self, component: u64) -> Option<()> {
        let pages = pages();
        let root = root(component)?;
        if !in_image(root.class()?) || self.last == (component, root.0) {
            return None;
        }
        self.last = (component, root.0);
        if TopBar::is_bar(component) {
            self.top_bar.bar(component);
        }
        if let Some(accent) = context().accent {
            self.colors.run(accent);
            color::recolor_tree(root, accent, self.colors.done());
            let now = ticks();
            self.late.retain(|late| late.component != component);
            self.late.push(Late {
                component,
                root,
                seen: now,
                walked: now,
            });
        }
        self.gear.wait(component, root);
        cards::training(root);
        cards::career(root);
        let flash = context().build.flash.as_ref();
        if flash.is_none_or(|flash| !flash.home) {
            cards::specialties(root);
            self.top_bar.corner(component, root);
        }
        let mut queue = VecDeque::from([(root, 0)]);
        let mut seen = 0;
        while let Some((element, depth)) = queue.pop_front() {
            if seen == 400 {
                break;
            }
            seen += 1;
            let kids = element.kids()?;
            if home::is_column(element, &kids) == Some(true) {
                home::apply(element, &kids);
                break;
            }
            if TopBar::is_tabs(&kids) {
                self.top_bar.tabs(component, element, &kids);
                break;
            }
            if component == self.top_bar.component && TopBar::is_tab_group(&kids) {
                self.top_bar.wait_for_labels(element);
            }
            if kids.len() >= 3
                && element.is(pages.element)
                && cards::play_tiles(&kids) == Some(true)
            {
                super::play_page();
                break;
            }
            if (3..=6).contains(&kids.len())
                && (element.is(pages.container) || element.is(pages.element))
            {
                if let Some(page) = cards::cards(element, &kids) {
                    if page.is_some() {
                        self.list = page;
                    }
                    break;
                }
            }
            if depth < 4 {
                let room = 4096usize.saturating_sub(queue.len() + seen);
                queue.extend(kids.iter().take(room).map(|&kid| (kid, depth + 1)));
            }
        }
        Some(())
    }
}

fn root(component: u64) -> Option<Element> {
    let pages = pages();
    let document = mem::pointer(component + u64::from(pages.document))?;
    let object = mem::pointer(document + 8)?;
    let slot = mem::pointer(object + u64::from(pages.root_slot))?;
    Some(Element(mem::pointer(slot + 0x20)?))
}
