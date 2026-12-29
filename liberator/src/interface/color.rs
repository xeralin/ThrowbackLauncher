use super::builds::{Animation, Method, Pages};
use super::{context, mem, pages};

const NAMED: [(u32, bool); 5] = [
    (0x5DE1_40DC, false),
    (0x5918_8343, true),
    (0x59CF_2F6A, false),
    (0x5BF4_228D, true),
    (0x5B06_064D, false),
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
const BLENDED: [u64; 2] = [0x30, 0x38];
const COLOR: i64 = 0xF8;
const LIST_LENGTH: u64 = 0x10;
const LIST_VALUES: u64 = 0x18;
const VALUE_SIZE: u64 = 0x18;
const VALUE_KIND: u64 = 0x14;
const COLOR_KIND: u8 = 0x10;

type Tint = unsafe extern "system" fn(u64, u32, u64, f32) -> u32;
type Blend = unsafe extern "system" fn(u64) -> u64;
type Assign = unsafe extern "system" fn(u64, u64, u64, u64, u64) -> u64;
type Multiply = unsafe extern "system" fn(u64, u64, u64, u64, u64, u64) -> u64;

#[derive(Clone, Copy)]
pub struct Accent {
    pub primary: u32,
    pub secondary: u32,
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

pub fn hook(pages: &Pages) -> bool {
    context().accent.is_none()
        || pages.tint.hook(tint as Tint as usize)
            && pages.label_tint.hook(label_tint as Tint as usize)
            && pages.blend.as_ref().is_none_or(|blend| {
                blend.start.hook(start as Blend as usize)
                    && blend.restart.hook(restart as Blend as usize)
                    && blend.assign.hook(assign as Assign as usize)
            })
            && pages
                .multiply
                .as_ref()
                .is_none_or(|operation| operation.hook(multiply as Multiply as usize))
}

unsafe extern "system" fn tint(element: u64, above: u32, color: u64, opacity: f32) -> u32 {
    let original: Tint = core::mem::transmute(pages().tint.original());
    original(element, above, accented(color), opacity)
}

unsafe extern "system" fn label_tint(label: u64, above: u32, color: u64, opacity: f32) -> u32 {
    let original: Tint = core::mem::transmute(pages().label_tint.original());
    original(label, above, accented(color), opacity)
}

unsafe extern "system" fn start(animation: u64) -> u64 {
    blend(animation, &animations().start)
}

unsafe extern "system" fn restart(animation: u64) -> u64 {
    blend(animation, &animations().restart)
}

unsafe fn blend(animation: u64, method: &Method) -> u64 {
    let element = mem::pointer(animation + 0x20).and_then(|owner| mem::pointer(owner + 0x20));
    let current =
        element.map(|element| element.wrapping_add_signed(COLOR + i64::from(pages().third)));
    let ends = BLENDED.map(|offset| animation + offset);
    ends.into_iter().chain(current).for_each(recolor);
    let original: Blend = core::mem::transmute(method.original());
    original(animation)
}

unsafe extern "system" fn assign(
    property: u64,
    status: u64,
    animation: u64,
    value: u64,
    part: u64,
) -> u64 {
    recolor(value);
    let original: Assign = core::mem::transmute(animations().assign.original());
    original(property, status, animation, value, part)
}

unsafe extern "system" fn multiply(
    script: u64,
    status: u64,
    state: u64,
    factors: u64,
    kinds: u64,
    product: u64,
) -> u64 {
    if mem::read::<u64>(factors + LIST_LENGTH) == Some(2) {
        if let Some(values) = mem::pointer(factors + LIST_VALUES) {
            [values, values + VALUE_SIZE]
                .into_iter()
                .filter(|value| mem::read(value + VALUE_KIND) == Some(COLOR_KIND))
                .for_each(recolor);
        }
    }
    let original: Multiply = core::mem::transmute(pages().multiply.as_ref().unwrap().original());
    original(script, status, state, factors, kinds, product)
}

fn recolor(color: u64) {
    if let Some(value) = mem::read(color) {
        mem::write(color, accented(value));
    }
}

fn animations() -> &'static Animation {
    pages().blend.as_ref().unwrap()
}

fn accented(color: u64) -> u64 {
    let Some(accent) = context().accent else {
        return color;
    };
    let name = color as u32;
    let [.., red, green, blue, _] = color.to_le_bytes();
    let known = if name == 0 {
        let rgb = u32::from_be_bytes([0, red, green, blue]);
        LITERAL.iter().find(|known| known.0 == rgb)
    } else {
        NAMED.iter().find(|known| known.0 == name)
    };
    let Some(&(_, light)) = known else {
        return color;
    };
    let rgb = if light {
        accent.secondary
    } else {
        accent.primary
    };
    color & !(0xFF_FFFF << 32) | u64::from(rgb.swap_bytes() >> 8) << 32
}
