use std::time::Duration;

use crate::ui::{Bound, px, units};
use gpui::{
    App, Bounds, CursorStyle, Div, ElementId, InteractiveElement, ParentElement, Pixels, Stateful,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder,
};

use crate::ui::motion::{self, EASE_IN_OUT, EASE_OUT, FAST, sub};
use crate::ui::theme::{
    BORDER, FONT_DISPLAY_BOLD, FONT_MONO_12, SURFACE, SURFACE_2, TEXT, TEXT_LABEL, TEXT_MUTED,
    TEXT_UI, Theme, Typeface,
};

const INDICATOR: Duration = Duration::from_millis(300);
const GAP: f32 = 4.;
const PAD: f32 = 16.;

pub struct Tab {
    pub label: &'static str,
    pub disabled: bool,
}

pub fn tabs(
    id: &'static str,
    items: &[Tab],
    active: usize,
    on_select: Bound<usize>,
    window: &mut Window,
    cx: &mut App,
) -> Div {
    let key = ElementId::from(id);
    let action = Theme::get(cx).action.solid();
    let spans = window.use_keyed_state(sub(&key, "spans"), cx, |_, _| Vec::<Bounds<Pixels>>::new());
    let (left, width) = {
        let spans = spans.read(cx);
        match (spans.first(), spans.get(active)) {
            (Some(first), Some(tab)) => (units(tab.left() - first.left()), units(tab.size.width)),
            _ => (0., 0.),
        }
    };
    let left = motion::transition(sub(&key, "left"), left, INDICATOR, EASE_OUT, window, cx);
    let width = motion::transition(sub(&key, "width"), width, INDICATOR, EASE_OUT, window, cx);

    let mut tabs = div()
        .on_children_prepainted(move |bounds, window, cx| {
            if *spans.read(cx) != bounds {
                spans.update(cx, |spans, _| *spans = bounds);
                window.request_animation_frame();
            }
        })
        .flex()
        .gap(px(GAP));
    for (index, item) in items.iter().enumerate() {
        let current = index == active;
        let id = sub(&key, item.label);
        let hover = motion::hover(&id, FAST, window, cx);
        let color = if current {
            TEXT.solid()
        } else if item.disabled {
            TEXT_MUTED.alpha(0.4)
        } else {
            TEXT_MUTED.mix(TEXT, hover.amount).solid()
        };
        let tab = div()
            .id(id)
            .py(px(8.))
            .rounded(px(6.))
            .face(FONT_MONO_12, TEXT_LABEL)
            .text_color(color)
            .map(|element| hover.follow(element));
        let tab = if item.disabled {
            tab.when(!current, |tab| tab.cursor(CursorStyle::OperationNotAllowed))
        } else {
            let select = on_select.clone();
            tab.on_click(move |_, window, cx| select(index, window, cx))
        };
        tabs = tabs.child(tab.px(px(PAD)).child(item.label.to_uppercase()));
    }
    let indicator = div()
        .absolute()
        .left(px(left))
        .bottom(px(-1.))
        .w(px(width))
        .h(px(2.))
        .bg(action);
    let rule = div()
        .absolute()
        .left_0()
        .right_0()
        .bottom_0()
        .h(px(1.))
        .bg(BORDER.solid());
    div()
        .flex()
        .justify_between()
        .pb(px(1.))
        .child(rule)
        .child(div().child(tabs).child(indicator))
}

pub fn segments() -> Div {
    div()
        .flex()
        .gap(px(1.))
        .rounded(px(8.))
        .border_1()
        .border_color(BORDER.solid())
        .bg(BORDER.solid())
}

pub fn segment(
    label: &'static str,
    active: bool,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    let id = ElementId::from(label);
    let hover = motion::hover(&id, FAST, window, cx);
    let lit = if active { 1. } else { 0. };
    let lit = motion::transition(sub(&id, "active"), lit, FAST, EASE_IN_OUT, window, cx);
    div()
        .id(id)
        .flex()
        .flex_grow_1()
        .items_center()
        .justify_center()
        .min_h(px(30.))
        .px(px(9.5))
        .bg(SURFACE.mix(SURFACE_2, lit).solid())
        .face(FONT_DISPLAY_BOLD, TEXT_UI)
        .text_color(TEXT_MUTED.mix(TEXT, lit.max(hover.amount)).solid())
        .whitespace_nowrap()
        .map(|element| hover.follow(element))
        .debug_selector(move || label.to_owned())
        .child(div().top(px(1.)).child(label))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{IntoElement, Modifiers, TestAppContext, point};

    use super::*;
    use crate::ui::testing::mount;

    #[gpui::test]
    fn a_click_selects_only_enabled_tabs(cx: &mut TestAppContext) {
        let state = Rc::new(RefCell::new((0, [false, true, false, false])));
        let shown = state.clone();
        let cx = mount(cx, move |window, cx| {
            let (active, disabled) = *shown.borrow();
            let tab = |label, disabled| Tab { label, disabled };
            let labels = ["One", "Two", "Three", "Four"];
            let store = shown.clone();
            tabs(
                "probe",
                &[0, 1, 2, 3].map(|index| tab(labels[index], disabled[index])),
                active,
                Rc::new(move |index, window, _| {
                    store.borrow_mut().0 = index;
                    window.refresh();
                }),
                window,
                cx,
            )
            .into_any_element()
        });
        let active = || state.borrow().0;
        let set = |next, cx: &mut gpui::VisualTestContext| {
            *state.borrow_mut() = next;
            cx.update(|window, _| window.refresh());
        };
        let two = point(px(88.), px(15.));
        cx.simulate_click(two, Modifiers::default());
        assert_eq!(active(), 0);
        set((0, [false; 4]), cx);
        cx.simulate_click(two, Modifiers::default());
        assert_eq!(active(), 1);
    }
}
