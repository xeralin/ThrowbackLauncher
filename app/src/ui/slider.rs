use std::rc::Rc;

use crate::ui::{Bound, Handler, px, units};
use gpui::{
    App, DispatchPhase, Div, ElementId, HitboxBehavior, InteractiveElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Stateful, Styled, Window,
    canvas, div, linear_color_stop, linear_gradient, prelude::FluentBuilder, relative,
};

use crate::ui::theme::{BLACK, BORDER, TEXT, Theme, hex, shadow};

const HEIGHT: f32 = 20.;
const THUMB: f32 = 16.;

pub struct Range {
    pub min: f64,
    pub max: f64,
    pub step: f64,
}

impl Range {
    fn snap(&self, value: f64) -> f64 {
        let steps = ((value - self.min) / self.step).round();
        (self.min + steps * self.step).clamp(self.min, self.max)
    }

    fn fraction(&self, value: f64) -> f32 {
        ((value - self.min) / (self.max - self.min)) as f32
    }
}

pub fn slider(
    id: impl Into<ElementId>,
    range: Range,
    value: f64,
    stops: &[u32],
    (on_change, on_done): (Bound<f64>, Handler),
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    let id = id.into();
    let range = Rc::new(range);
    let dragging = window.use_keyed_state(id.clone(), cx, |_, _| false);
    let thumb = Theme::get(cx).action;

    let spans = stops.len() - 1;
    let track = div()
        .absolute()
        .inset_0()
        .flex()
        .children(stops.windows(2).enumerate().map(|(index, pair)| {
            div()
                .flex_1()
                .h_full()
                .when(index == 0, |span| span.rounded_l(px(HEIGHT / 2.)))
                .when(index + 1 == spans, |span| span.rounded_r(px(HEIGHT / 2.)))
                .bg(linear_gradient(
                    90.,
                    linear_color_stop(hex(pair[0]).solid(), 0.),
                    linear_color_stop(hex(pair[1]).solid(), 1.),
                ))
        }));

    let sensor = {
        let range = range.clone();
        canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |bounds, hitbox, window, _| {
                let place = Rc::new(move |x: Pixels, window: &mut Window, cx: &mut App| {
                    let travel = units(bounds.size.width) - THUMB;
                    let offset = units(x - bounds.left()) - THUMB / 2.;
                    let fraction = f64::from((offset / travel).clamp(0., 1.));
                    let next = range.snap(range.min + fraction * (range.max - range.min));
                    if next != value {
                        on_change(next, window, cx);
                    }
                });
                let (pressed, moved, released) = (dragging.clone(), dragging.clone(), dragging);
                let drag = place.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == MouseButton::Left
                        && hitbox.is_hovered(window)
                    {
                        pressed.update(cx, |dragging, _| *dragging = true);
                        place(event.position.x, window, cx);
                    }
                });
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble && *moved.read(cx) {
                        drag(event.position.x, window, cx);
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && event.button == MouseButton::Left
                        && *released.read(cx)
                    {
                        released.update(cx, |dragging, _| *dragging = false);
                        on_done(window, cx);
                    }
                });
            },
        )
        .absolute()
        .inset_0()
    };

    div()
        .id(id)
        .w_full()
        .min_w_0()
        .h(px(HEIGHT))
        .rounded(px(HEIGHT / 2.))
        .border_1()
        .border_color(BORDER.solid())
        .child(track)
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .right(px(THUMB))
                .child(
                    div()
                        .absolute()
                        .top(px((HEIGHT - 2. - THUMB) / 2.))
                        .left(relative(range.fraction(value)))
                        .size(px(THUMB))
                        .rounded(px(THUMB / 2.))
                        .border_2()
                        .border_color(TEXT.solid())
                        .bg(thumb.solid())
                        .cursor_pointer()
                        .shadow(vec![shadow(0., 1., 2., 0., BLACK.alpha(0.45))]),
                ),
        )
        .child(sensor)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use gpui::{IntoElement, Modifiers, TestAppContext, point};

    use super::*;
    use crate::ui::testing::mount;

    #[gpui::test]
    fn dragging_sets_the_value_and_reports_the_release(cx: &mut TestAppContext) {
        let value = Rc::new(RefCell::new(10.));
        let done = Rc::new(RefCell::new(0));
        let (shown, counted) = (value.clone(), done.clone());
        let cx = mount(cx, move |window, cx| {
            let (store, count) = (shown.clone(), counted.clone());
            slider(
                "probe",
                Range {
                    min: 0.,
                    max: 359.,
                    step: 1.,
                },
                *shown.borrow(),
                &[0xff0000, 0x00ff00],
                (
                    Rc::new(move |next, window, _| {
                        *store.borrow_mut() = next;
                        window.refresh();
                    }),
                    Rc::new(move |_, _| *count.borrow_mut() += 1),
                ),
                window,
                cx,
            )
            .into_any_element()
        });
        let right = cx.update(|window, _| window.viewport_size().width) - px(1.);
        let (left, none) = (MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_down(point(px(1.), px(10.)), left, none);
        assert_eq!(*value.borrow(), 0.);
        cx.simulate_mouse_move(point(right, px(10.)), left, none);
        assert_eq!(*value.borrow(), 359.);
        assert_eq!(*done.borrow(), 0);
        cx.simulate_mouse_up(point(right, px(10.)), left, none);
        assert_eq!(*done.borrow(), 1);
    }

    #[test]
    fn values_snap_to_the_step_grid() {
        let range = Range {
            min: 0.,
            max: 1.,
            step: 0.01,
        };
        assert_eq!(range.snap(0.654), 0.65);
        assert_eq!(range.snap(1.2), 1.);
        assert_eq!(range.snap(-0.3), 0.);
    }
}
