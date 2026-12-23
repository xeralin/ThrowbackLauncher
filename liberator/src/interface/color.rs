use std::sync::atomic::{AtomicBool, Ordering};

use super::builds::Colors;
use super::element::Element;
use super::{at, in_image, mem, pages, ticks};

const NAMED: [(u32, u32, bool); 5] = [
    (0x5DE1_40DC, 0x36A9E1, false),
    (0x5918_8343, 0x01FFE5, true),
    (0x59CF_2F6A, 0x2BA1E7, false),
    (0x5BF4_228D, 0x00FFE4, true),
    (0x5B06_064D, 0x21CEEA, false),
];
const LITERAL: [(u32, bool); 8] = [
    (0x00FFE5, true),
    (0x00FFE6, true),
    (0x01FFE5, true),
    (0x00FFE4, true),
    (0x85E5F4, true),
    (0x428EE0, false),
    (0x1F98FF, false),
    (0xC0A6FC, false),
];
const COLOR_PROPERTY: u32 = 0xCD18_ECFA;
const COLOR_VARIANT: u32 = 0x12;
const VARIANT_KIND: u64 = 0x14;
const RETRY_MS: u32 = 250;

static LATE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
pub struct Accent {
    pub primary: u32,
    pub secondary: u32,
}

impl Accent {
    fn bytes(self, light: bool) -> [u8; 3] {
        let [_, red, green, blue] = if light {
            self.secondary.to_be_bytes()
        } else {
            self.primary.to_be_bytes()
        };
        [red, green, blue]
    }
}

pub fn accent(primary: u32) -> Accent {
    let primary = primary & 0xFF_FFFF;
    let lighten = |shift: u32| {
        let channel = primary >> shift & 0xFF;
        (channel + (255 - channel) * 45 / 100) << shift
    };
    Accent {
        primary,
        secondary: lighten(16) | lighten(8) | lighten(0),
    }
}

#[derive(Default)]
pub struct Pass {
    done: bool,
    tried: u32,
}

impl Pass {
    pub fn due(&self) -> bool {
        !self.done && ticks().wrapping_sub(self.tried) >= RETRY_MS
    }

    pub fn done(&self) -> bool {
        self.done
    }

    pub fn run(&mut self, accent: Accent) {
        if self.done {
            LATE.store(true, Ordering::Relaxed);
            return;
        }
        self.tried = ticks();
        if table(accent) == 0 {
            return;
        }
        templates(accent);
        self.done = true;
    }
}

pub fn late(accent: Accent) {
    if !LATE.swap(false, Ordering::Relaxed) {
        return;
    }
    templates(accent);
}

fn table(accent: Accent) -> usize {
    let (offset, class, second, hash, color) = match pages().colors {
        Colors::Old { class2 } => (0x18, at(class2), None, 0x10, 0x20),
        Colors::New { class, class2 } => (0, at(class), Some(at(class2)), 0x20, 0x10),
    };
    let mut entries = 0;
    mem::each(offset, class, class, |entry| {
        if second.is_some_and(|second| mem::read::<u64>(entry + 8) != Some(second)) {
            return;
        }
        entries += 1;
        let Some(name) = mem::read::<u32>(entry + hash) else {
            return;
        };
        if let Some(named) = NAMED.iter().find(|named| named.0 == name) {
            mem::write(entry + color, accent.bytes(named.2));
        }
    });
    entries
}

fn templates(accent: Accent) {
    mem::scan(8, |address, chunk, starts| {
        let end = starts.min(chunk.len().saturating_sub(7));
        let mut offset = 0;
        while let Some(found) = candidate(&chunk[..end + 3], offset) {
            offset = found + 1;
            if found >= end {
                continue;
            }
            let copy: [u8; 8] = chunk[found..found + 8].try_into().unwrap();
            let name = u32::from_le_bytes([copy[0], copy[1], copy[2], copy[3]]);
            let rgb = u32::from_be_bytes([0, copy[4], copy[5], copy[6]]);
            let Some(&(_, _, light)) = NAMED
                .iter()
                .find(|named| named.0 == name && named.1 == rgb && copy[7] == 0)
            else {
                continue;
            };
            let live = address + found as u64;
            if mem::read(live) == Some(copy) {
                mem::write(live + 4, accent.bytes(light));
            }
        }
        literals(accent, address, &chunk[..starts]);
    });
}

fn literals(accent: Accent, address: u64, chunk: &[u8]) {
    for (index, word) in chunk.as_chunks::<8>().0.iter().enumerate() {
        let live = address + 8 * index as u64;
        if u64::from_le_bytes(*word) as u32 == COLOR_PROPERTY {
            let table = mem::read::<u64>(live - 8).filter(|&table| in_image(table));
            if let (Some(_), Some(field)) = (table, mem::read::<[u8; 8]>(live + 8)) {
                paint(accent, live + 8, field);
            }
        } else if literal(*word).is_some()
            && mem::read::<u32>(live + VARIANT_KIND) == Some(COLOR_VARIANT)
        {
            paint(accent, live, *word);
        }
    }
}

fn literal(field: [u8; 8]) -> Option<bool> {
    let value = u64::from_le_bytes(field);
    if value as u32 != 0 || value >> 56 != 0 || value == 0 {
        return None;
    }
    let rgb = u32::from_be_bytes([0, field[4], field[5], field[6]]);
    LITERAL
        .iter()
        .find(|literal| literal.0 == rgb)
        .map(|literal| literal.1)
}

fn paint(accent: Accent, field: u64, value: [u8; 8]) {
    if let Some(light) = literal(value) {
        if mem::read(field) == Some(value) {
            mem::write(field + 4, accent.bytes(light));
        }
    }
}

fn candidate(chunk: &[u8], from: usize) -> Option<usize> {
    use core::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
    };
    let high = chunk.get(3..)?;
    let mut at = from;
    while at + 16 <= high.len() {
        let hits = unsafe {
            let block = _mm_loadu_si128(high.as_ptr().add(at).cast::<__m128i>());
            let masked = _mm_and_si128(block, _mm_set1_epi8(0xF9u8 as i8));
            _mm_movemask_epi8(_mm_cmpeq_epi8(masked, _mm_set1_epi8(0x59)))
        };
        if hits != 0 {
            return Some(at + hits.trailing_zeros() as usize);
        }
        at += 16;
    }
    high[at.min(high.len())..]
        .iter()
        .position(|byte| byte & 0xF9 == 0x59)
        .map(|found| at + found)
}

fn rgb(element: Element) -> Option<u32> {
    let [red, green, blue] = mem::read::<[u8; 3]>(
        element
            .0
            .wrapping_add_signed(i64::from(0xFC + pages().third)),
    )?;
    Some(u32::from_be_bytes([0, red, green, blue]))
}

fn role(element: Element, applied: Option<Accent>, strict: bool) -> Option<bool> {
    let name = mem::read::<u32>(
        element
            .0
            .wrapping_add_signed(i64::from(0xF8 + pages().third)),
    )?;
    if let Some(&(_, source, light)) = NAMED.iter().find(|named| named.0 == name) {
        return (!strict || rgb(element)? == source).then_some(light);
    }
    if name != 0 {
        return None;
    }
    let rgb = rgb(element)?;
    if let Some(literal) = LITERAL.iter().find(|literal| literal.0 == rgb) {
        return Some(literal.1);
    }
    let applied = applied.filter(|_| rgb != 0)?;
    if rgb == applied.primary {
        Some(false)
    } else if rgb == applied.secondary {
        Some(true)
    } else {
        None
    }
}

fn recolor(element: Element, accent: Accent, applied: Option<Accent>, strict: bool) {
    let Some(light) = role(element, applied, strict) else {
        return;
    };
    let pages = pages();
    let [red, green, blue] = accent.bytes(light);
    let color = element.0.wrapping_add_signed(i64::from(0xFC + pages.third));
    if mem::read::<[u8; 3]>(color) == Some([red, green, blue]) {
        return;
    }
    mem::write(color, [red, green, blue]);
    mem::write(
        element
            .0
            .wrapping_add_signed(i64::from(0x168 - pages.upper)),
        [blue, green, red],
    );
    element.dirty(pages.repaint);
}

pub fn recolor_tree(root: Element, accent: Accent, applied: bool) {
    let applied = applied.then_some(accent);
    walk(root, |element| recolor(element, accent, applied, false));
}

pub fn recolor_late(root: Element, accent: Accent) {
    walk(root, |element| recolor(element, accent, None, true));
}

fn walk(root: Element, mut each: impl FnMut(Element)) {
    let mut stack = vec![root];
    let mut walked = 0;
    while let Some(element) = stack.pop() {
        if walked == 20000 {
            break;
        }
        walked += 1;
        each(element);
        if let Some(kids) = element.kids() {
            let room = 8192usize.saturating_sub(stack.len());
            stack.extend(kids.iter().take(room));
        }
    }
}
