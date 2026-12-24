use core::ops::Deref;

use super::{at, mem, pages};

pub const SCALE_X: i32 = 0x10;
pub const SCALE_Y: i32 = 0x24;
pub const X: i32 = 0x40;
pub const Y: i32 = 0x44;
pub const NEXT_X: i32 = 0x90;
pub const DRAWN_X: i32 = 0xB0;
pub const DRAWN_Y: i32 = 0xB4;
pub const WIDTH: i32 = 0xD0;
pub const HEIGHT: i32 = 0xD4;
const WALK_KIDS: u64 = 0x48;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Element(pub u64);

pub struct Kids {
    list: [Element; 64],
    len: usize,
}

impl Deref for Kids {
    type Target = [Element];

    fn deref(&self) -> &[Element] {
        &self.list[..self.len]
    }
}

pub struct Text {
    bytes: [u8; 40],
    len: usize,
}

impl Text {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    pub fn is(&self, name: &str) -> bool {
        self.bytes() == name.as_bytes()
    }

    fn trimmed(&self) -> &[u8] {
        let end = self.bytes().iter().rposition(|&byte| byte != b' ');
        &self.bytes[..end.map_or(0, |end| end + 1)]
    }
}

pub fn near(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.5
}

type Marker = unsafe extern "win64" fn(u64, u64);
type Recompute = unsafe extern "win64" fn(u64);

impl Element {
    fn field(self, offset: i32) -> u64 {
        self.0.wrapping_add_signed(i64::from(offset))
    }

    pub fn is(self, class: u32) -> bool {
        mem::plausible(self.0) && mem::read::<u64>(self.0) == Some(at(class))
    }

    pub fn class(self) -> Option<u64> {
        mem::read(self.0)
    }

    pub fn float(self, offset: i32) -> Option<f32> {
        mem::read(self.field(offset))
    }

    pub fn set_float(self, offset: i32, value: f32) -> Option<()> {
        mem::write(self.field(offset), value).then_some(())
    }

    pub fn x(self) -> Option<f32> {
        self.float(X)
    }

    pub fn y(self) -> Option<f32> {
        self.float(Y)
    }

    pub fn width(self) -> Option<f32> {
        self.float(WIDTH)
    }

    pub fn height(self) -> Option<f32> {
        self.float(HEIGHT)
    }

    pub fn description(self) -> Option<u64> {
        mem::read(self.field(0x150 - pages().upper))
    }

    fn has_kids(self) -> Option<bool> {
        let walk = |class: u64| mem::read::<u64>(class + WALK_KIDS);
        Some(walk(self.class()?)? == walk(at(pages().container))?)
    }

    pub fn kids(self) -> Option<Kids> {
        let mut kids = Kids {
            list: [Element(0); 64],
            len: 0,
        };
        if !self.has_kids()? {
            return Some(kids);
        }
        let shift = pages().kids;
        let count = mem::read::<u32>(self.field(0x184 - shift))?.min(64);
        let array = mem::read::<u64>(self.field(0x188 - shift))?;
        if !mem::plausible(array) {
            return Some(kids);
        }
        for index in 0..u64::from(count) {
            let slot = mem::read::<u64>(array + 8 * index)?;
            if !mem::plausible(slot) {
                continue;
            }
            let kid = mem::read::<u64>(slot + 0x20)?;
            if mem::plausible(kid) {
                kids.list[kids.len] = Element(kid);
                kids.len += 1;
            }
        }
        Some(kids)
    }

    pub fn visible(self) -> Option<bool> {
        Some(mem::read::<u16>(self.field(0x174 - pages().upper))? & 1 != 0)
    }

    pub fn set_visible(self, on: bool) -> Option<()> {
        let flags = self.field(0x174 - pages().upper);
        let was = mem::read::<u16>(flags)?;
        if (was & 1 != 0) == on {
            return Some(());
        }
        mem::write(flags, if on { was | 1 } else { was & !1 }).then_some(())?;
        self.recompute()
    }

    fn recompute(self) -> Option<()> {
        let pages = pages();
        if let Some(function) = pages.recompute {
            let function: Recompute = unsafe { core::mem::transmute(at(function)) };
            return mem::attempt(|| unsafe { function(self.0) }).then_some(());
        }
        let flags = self.field(0x174 - pages.upper);
        let was = mem::read::<u16>(flags)?;
        let drawn = |offset| Some(self.float(offset)?.abs() > 1e-6);
        let on = was & 1 != 0
            && drawn(0x164 - pages.upper)?
            && drawn(DRAWN_X)?
            && drawn(DRAWN_Y)?
            && drawn(0xB8)?;
        mem::write(flags, if on { was | 0x20 } else { was & !0x20 }).then_some(())?;
        if (was & 0x20 != 0) == on {
            return Some(());
        }
        let byte = self.field(0x16A);
        mem::write(byte, mem::read::<u8>(byte)? & 0xBF).then_some(())?;
        self.dirty(0x40_0000);
        Some(())
    }

    pub fn dirty(self, flags: u64) {
        let function: Marker = unsafe { core::mem::transmute(at(pages().dirty)) };
        mem::attempt(|| unsafe { function(self.0, flags) });
    }

    pub fn move_x(self, x: f32) -> Option<()> {
        self.place(X, NEXT_X, 0xE0, x)
    }

    pub fn move_y(self, y: f32) -> Option<()> {
        self.place(Y, 0x94, 0xE4, y)
    }

    fn place(self, first: i32, second: i32, third: i32, value: f32) -> Option<()> {
        self.set_float(first, value)?;
        self.set_float(second, value)?;
        self.set_float(third + pages().third, value)?;
        self.dirty(0x3E);
        Some(())
    }

    pub fn label(self) -> Option<Text> {
        let pages = pages();
        if !self.is(pages.label) {
            return None;
        }
        let mut string = mem::pointer(self.field(pages.label_text as i32))?;
        let mut wide = false;
        if let Some(via) = pages.label_via {
            string = mem::read::<u64>(string + 8)?;
            string = mem::read::<u64>(string.checked_add(u64::from(via))?)?;
            wide = pages.label_wide;
        }
        let len = mem::read::<u32>(string)? as usize;
        let mut text = Text {
            bytes: [0; 40],
            len,
        };
        if len == 0 || len > text.bytes.len() {
            return None;
        }
        if wide {
            let mut units = [0u16; 40];
            for (index, unit) in units[..len].iter_mut().enumerate() {
                *unit = mem::read(string + 0xC + 2 * index as u64)?;
            }
            for (byte, unit) in text.bytes.iter_mut().zip(units) {
                *byte = u8::try_from(unit).ok().filter(u8::is_ascii).unwrap_or(b'?');
            }
        } else {
            mem::copy(string + 0xC, &mut text.bytes[..len]).then_some(())?;
        }
        text.len = text
            .bytes()
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(len);
        Some(text)
    }

    pub fn first_label(self, depth: u32) -> Option<Text> {
        if let Some(text) = self.label() {
            return Some(text);
        }
        if depth == 0 {
            return None;
        }
        self.kids()?
            .iter()
            .find_map(|kid| kid.first_label(depth - 1))
    }

    pub fn named(self, depth: u32, names: &[&str]) -> Option<usize> {
        self.find(depth, names, Text::trimmed)
    }

    pub fn titled(self, depth: u32, names: &[&str]) -> Option<usize> {
        self.find(depth, names, Text::bytes)
    }

    fn find(self, depth: u32, names: &[&str], read: fn(&Text) -> &[u8]) -> Option<usize> {
        if let Some(text) = self.label() {
            let found = names.iter().position(|name| read(&text) == name.as_bytes());
            if found.is_some() {
                return found;
            }
        }
        if depth == 0 {
            return None;
        }
        self.kids()?
            .iter()
            .find_map(|kid| kid.find(depth - 1, names, read))
    }
}
