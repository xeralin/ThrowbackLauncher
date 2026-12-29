use super::{at, context, mem};

const ESC: u32 = 0x7D7;

type OnKey = unsafe extern "system" fn(u64, u32);

pub fn enable() {
    let Some(quit) = &context().build.quit else {
        return;
    };
    if mem::replace(
        at(quit.key_slot),
        at(quit.on_key),
        on_key as *const () as u64,
    ) {
        mem::replace(
            at(quit.play_slot),
            at(quit.play_blocks),
            play_allows as *const () as u64,
        );
    }
}

unsafe extern "system" fn on_key(menu: u64, action: u32) {
    let Some(quit) = &context().build.quit else {
        return;
    };
    if action != ESC || mem::read::<u8>(menu + u64::from(quit.moving)) == Some(0) {
        let original: OnKey = core::mem::transmute(at(quit.on_key) as usize);
        original(menu, action);
    }
}

unsafe extern "system" fn play_allows(_: u64) -> bool {
    true
}
