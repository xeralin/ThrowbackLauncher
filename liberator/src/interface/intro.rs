use super::{at, context, mem};

type Ended = unsafe extern "system" fn();
type LoadTab = unsafe extern "system" fn(u64);

pub fn hook() -> bool {
    let intro = context().build.intro.as_ref();
    intro.is_none_or(|intro| intro.ended.hook(ended as Ended as usize))
}

unsafe extern "system" fn ended() {
    let Some(intro) = &context().build.intro else {
        return;
    };
    let original: Ended = core::mem::transmute(intro.ended.original());
    original();
    let Some(menu) = mem::pointer(at(intro.menu)) else {
        return;
    };
    let field = |offset: u32| mem::read::<u64>(menu + u64::from(offset));
    if field(intro.open).is_some_and(|open| open != 0) && field(intro.loader) == Some(0) {
        let load_tab: LoadTab = core::mem::transmute(at(intro.load_tab) as usize);
        load_tab(menu);
    }
}
