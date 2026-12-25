use std::collections::VecDeque;

use super::element::{near, Element, DRAWN_X, DRAWN_Y, SCALE_X, SCALE_Y};
use super::{in_image, mem, pages};

const KEEP: [&str; 2] = ["CUSTOM GAME", "TRAINING GROUNDS"];
const ONLINE: [&str; 8] = [
    "NEWCOMER",
    "QUICK MATCH",
    "UNRANKED",
    "RANKED",
    "DEATHMATCH",
    "STANDARD",
    "QUICK PLAY",
    "Currently unavailable",
];
const PHONE: [&str; 4] = [
    "Account phone number is not added.",
    "ADD PHONE",
    "Ranked Lock will occur at a later date",
    "ACTIVATE SECURITY",
];
const CARDS: [&str; 7] = [
    "TRAINING",
    "TACTICAL",
    "QUICK PLAY",
    "CUSTOM GAME",
    "CREATE ONLINE",
    "CREATE LOCAL",
    "JOIN LOCAL",
];
const SPECIALTIES: [&str; 4] = [
    "OPERATOR SPECIALTIES",
    "OPERATOR\nSPECIALTIES",
    "OPERATOR\rSPECIALTIES",
    "Operator Specialties",
];
const TUTORIALS: [&str; 2] = ["TUTORIALS", "Tutorials"];
const CAREER: [&str; 4] = ["REPLAYS", "MY RANK", "REPUTATION", "STATISTICS"];
const TILE_SCALE: f32 = 1.7;
const TILE_GAP: f32 = 24.0;
const COLUMN_X: f32 = 1444.0;
const KEY_REACH: u64 = 0x20000;

pub struct List([Element; 3]);

impl List {
    pub fn frame(&self) -> Option<()> {
        let class = pages().element;
        if self.0.iter().any(|item| !item.is(class)) {
            return None;
        }
        let [online, create, join] = self.0;
        let (first, second) = (online.y()?, create.y()?);
        if online.visible()? {
            online.set_visible(false)?;
        }
        if second > first + 1.0 && join.y()? > second + 1.0 {
            create.move_y(first)?;
            join.move_y(second)?;
        }
        Some(())
    }
}

pub fn play_tiles(kids: &[Element]) -> Option<bool> {
    let pages = pages();
    let mut column = None;
    for &kid in kids.iter().filter(|kid| kid.is(pages.container)) {
        let cells = kid.kids()?;
        let names = |name| cells.iter().any(|cell| cell.named(6, &KEEP) == Some(name));
        if names(0) && names(1) {
            column = Some((kid, cells));
            break;
        }
    }
    let Some((keep, cells)) = column else {
        return Some(false);
    };
    let group = |kid: &&Element| {
        **kid != keep && kid.is(pages.container) && kid.named(7, &ONLINE).is_some()
    };
    if !kids.iter().any(|kid| group(&kid))
        || cells.iter().any(|cell| cell.named(6, &ONLINE).is_some())
    {
        return Some(false);
    }
    for kid in kids.iter().filter(group) {
        kid.set_visible(false)?;
    }
    for kid in kids {
        if *kid != keep && kid.is(pages.element) && kid.named(2, &PHONE).is_some() {
            kid.set_visible(false)?;
        }
    }
    let width = cells[0].width()? * TILE_SCALE;
    let height = cells[0].height()? * TILE_SCALE;
    let count = cells.len() as f32;
    let top = (1080.0 + 130.0 - height) / 2.0 - keep.y()?;
    let left = (1920.0 - (count * width + (count - 1.0) * TILE_GAP)) / 2.0 - COLUMN_X;
    let custom = |cell: &&Element| cell.named(6, &KEEP[..1]).is_some();
    let others = cells.iter().filter(|cell| !custom(cell));
    for (place, cell) in others.chain(cells.iter().filter(custom)).enumerate() {
        for scale in [SCALE_X, SCALE_Y, DRAWN_X, DRAWN_Y] {
            cell.set_float(scale, TILE_SCALE)?;
        }
        cell.move_y(top)?;
        cell.move_x(left + place as f32 * (width + TILE_GAP))?;
    }
    Some(true)
}

pub fn cards(container: Element, cells: &[Element]) -> Option<Option<List>> {
    let mut card = [None; 7];
    for &cell in cells {
        if let Some(name) = cell.titled(6, &CARDS) {
            card[name].get_or_insert(cell);
        }
    }
    if let (Some(training), Some(custom)) = (card[0], card[3]) {
        for &cell in cells {
            if cell != training && cell != custom && cell.first_label(6).is_some() {
                cell.set_visible(false)?;
            }
        }
        let left = (container.width()? - training.width()?) / 2.0;
        custom.move_x(left)?;
        custom.move_y(0.0)?;
        training.move_x(left)?;
        training.move_y(custom.height()? + 12.0)?;
        return Some(None);
    }
    let (create, join) = (card[5]?, card[6]?);
    let online = card[4];
    let (online_x, online_y) = match online {
        Some(online) => (online.x()?, online.y()?),
        None => (0.0, 0.0),
    };
    let (create_x, create_y) = (create.x()?, create.y()?);
    if let Some(online) = online {
        online.set_visible(false)?;
    }
    let listed = online.filter(|_| near(online_x, create_x));
    let Some(online) = listed.filter(|_| join.x().is_some_and(|x| near(x, create_x))) else {
        create.move_x(0.0)?;
        create.move_y(0.0)?;
        join.move_x(create.width()? + 12.0)?;
        join.move_y(0.0)?;
        return Some(None);
    };
    let join_y = join.y()?;
    let first = online.description().filter(|&first| mem::plausible(first));
    let region = first
        .and_then(mem::region)
        .filter(|region| region.committed);
    if let (Some(first), Some(region)) = (first, region) {
        if create_y > online_y + 1.0 && join_y > create_y + 1.0 {
            let low = first.saturating_sub(KEY_REACH).max(region.base) & !3;
            let high = (first + KEY_REACH).min(region.base + region.size as u64);
            for key in (low..high.saturating_sub(0x17)).step_by(4) {
                let y = mem::read::<f32>(key + 0x14)?;
                if y != create_y && y != join_y {
                    continue;
                }
                let moves = mem::read::<u32>(key + 0xC)? == 0xA
                    && in_image(mem::read(key)?)
                    && (mem::read::<f32>(key + 0x10)? - create_x).abs() <= 600.0;
                if moves {
                    mem::write(key + 0x14, if y == create_y { online_y } else { create_y });
                }
            }
            for (card, to) in [(create, online_y), (join, create_y)] {
                let Some(description) = card.description().filter(|&at| mem::plausible(at)) else {
                    continue;
                };
                let (x, y) = (
                    mem::read::<f32>(description + 0x78)?,
                    mem::read::<f32>(description + 0x7C)?,
                );
                if near(x, card.x()?) && near(y, card.y()?) {
                    mem::write(description + 0x7C, to);
                }
            }
            create.move_y(online_y)?;
            join.move_y(create_y)?;
        }
    }
    Some(Some(List([online, create, join])))
}

pub fn training(root: Element) -> Option<()> {
    let kids = root.kids()?;
    let (mut coop, mut wolf) = (None, None);
    for &kid in kids.iter() {
        if coop.is_none() && kid.named(7, &["ONLINE CO-OP"]).is_some() {
            coop = Some(kid);
        } else if wolf.is_none() && kid.named(7, &["LONE WOLF"]).is_some() {
            wolf = Some(kid);
        }
    }
    if let (Some(coop), Some(_)) = (coop, wolf) {
        if coop.visible()? {
            coop.set_visible(false)?;
            return Some(());
        }
    }
    let titled = |kid: &Element| {
        kid.first_label(2)
            .is_some_and(|text| text.bytes().starts_with(b"TRAINING GROUNDS"))
    };
    if !kids.iter().any(titled) {
        return Some(());
    }
    for (left, &coop) in kids.iter().enumerate() {
        for (right, &wolf) in kids.iter().enumerate() {
            if left == right
                || coop.kids()?.len() < 2
                || wolf.kids()?.len() < 2
                || !near(coop.y()?, wolf.y()?)
            {
                continue;
            }
            let (place, apart) = (coop.x()?, wolf.x()? - coop.x()?);
            if !(150.0..=600.0).contains(&apart) {
                continue;
            }
            coop.set_visible(false)?;
            wolf.move_x(place)?;
            return Some(());
        }
    }
    Some(())
}

pub fn career(root: Element) -> Option<()> {
    let mut element = root;
    loop {
        let kids = element.kids()?;
        let replays = *kids
            .iter()
            .find(|kid| kid.named(8, &CAREER[..1]).is_some())?;
        for &kid in kids.iter().filter(|&&kid| kid != replays) {
            if kid.named(8, &CAREER[1..]).is_some() {
                kid.set_visible(false)?;
            }
        }
        element = replays;
    }
}

pub fn specialties(root: Element) -> Option<()> {
    let mut queue = VecDeque::from([root]);
    let mut queued = 1;
    while let Some(element) = queue.pop_front() {
        let kids = element.kids()?;
        let (mut card, mut tutorials) = (None, false);
        for &kid in kids.iter() {
            if card.is_none() && kid.named(6, &SPECIALTIES).is_some() {
                card = Some(kid);
            } else if !tutorials && kid.named(6, &TUTORIALS).is_some() {
                tutorials = true;
            }
        }
        if let (Some(card), true) = (card, tutorials) {
            if card.visible()? {
                card.set_visible(false)?;
            }
            return Some(());
        }
        let room = 1024usize.saturating_sub(queued);
        queued += kids.len().min(room);
        queue.extend(kids.iter().take(room));
    }
    Some(())
}
