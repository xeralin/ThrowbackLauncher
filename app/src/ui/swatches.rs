use crate::ui::{Bound, px};
use gpui::{
    App, Div, InteractiveElement, ParentElement, Stateful, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder,
};

use crate::ui::motion::{self, EASE_IN_OUT, FAST};
use crate::ui::theme::{BORDER, TEXT, hex};

const CELL: f32 = 24.;
const RING: f32 = 2.;
const INNER_RADIUS: f32 = 5.;

pub fn color_bar(
    id: &'static str,
    colors: &[u32],
    value: u32,
    on_select: Bound<u32>,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    let count = colors.len();
    let chosen = colors.iter().position(|color| *color == value);
    let mut bar = div()
        .id(id)
        .flex()
        .flex_none()
        .h(px(32.))
        .rounded(px(6.))
        .border_1()
        .border_color(BORDER.solid());
    for (index, color) in colors.iter().copied().enumerate() {
        let select = on_select.clone();
        let ring = motion::transition(
            (id, index),
            if chosen == Some(index) { 1. } else { 0. },
            FAST,
            EASE_IN_OUT,
            window,
            cx,
        );
        bar = bar.child(
            div()
                .id(index)
                .flex_none()
                .w(px(CELL))
                .h_full()
                .when(index == 0, |cell| cell.rounded_l(px(INNER_RADIUS)))
                .when(index + 1 == count, |cell| cell.rounded_r(px(INNER_RADIUS)))
                .bg(hex(color).solid())
                .border(px(RING))
                .border_color(TEXT.alpha(ring))
                .on_click(move |_, window, cx| select(color, window, cx)),
        );
    }
    bar
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{IntoElement, Modifiers, TestAppContext, point};

    use super::*;
    use crate::ui::testing::mount;

    #[gpui::test]
    fn a_click_picks_the_color(cx: &mut TestAppContext) {
        let colors = [0x111111, 0x222222, 0x333333];
        let value = Rc::new(RefCell::new(0x222222));
        let shown = value.clone();
        let cx = mount(cx, move |window, cx| {
            let store = shown.clone();
            color_bar(
                "probe",
                &colors,
                *shown.borrow(),
                Rc::new(move |color, window, _| {
                    *store.borrow_mut() = color;
                    window.refresh();
                }),
                window,
                cx,
            )
            .into_any_element()
        });
        cx.simulate_click(point(px(2.5 * CELL), px(16.)), Modifiers::default());
        assert_eq!(*value.borrow(), 0x333333);
        cx.simulate_click(point(px(0.5 * CELL), px(16.)), Modifiers::default());
        assert_eq!(*value.borrow(), 0x111111);
    }
}
