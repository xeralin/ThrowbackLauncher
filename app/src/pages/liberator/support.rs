use crate::ui::px;
use backend::settings::Flag;
use gpui::{
    App, Context, Div, ElementId, InteractiveElement, IntoElement, ParentElement, Render, Stateful,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder,
};

use super::{Mark, column_item};
use crate::data::liberator_builds::{SeasonRow, years};
use crate::model::Launcher;
use crate::ui::icon::{PALETTE, PICTURE, icon};
use crate::ui::kit::{box_text, code_chip, panel, table_cell};
use crate::ui::motion::{self, EASE_IN_OUT, FAST, sub};
use crate::ui::prose::{STEP, inline, step_box, steps};
use crate::ui::scroll::scroll;
use crate::ui::tabs::segments;
use crate::ui::theme::{
    FONT_BODY, FONT_BODY_SEMIBOLD, REM, SURFACE, SURFACE_2, TEXT, TEXT_MUTED, TEXT_UI, Theme,
    Typeface,
};

const GUIDE: [&str; 3] = [
    "Create a local custom game",
    "Select the game mode in the **Playlist** tab",
    "For any PvE mode, make sure all players are on the **blue team**, then start the match",
];
const OPTIONS: [(Flag, &str, &[u8]); 2] = [
    (Flag::EventBackgrounds, "Event backgrounds", PICTURE),
    (Flag::AccentSync, "Accent sync", PALETTE),
];
const GAP: f32 = 16.;
const BELOW: f32 = 20.;
const EVENT: f32 = 0.78 * REM;
const EVENT_LINE: f32 = 20.;
const EVENT_PAD: f32 = 6.;

fn season_rows(rows: &'static [SeasonRow]) -> Div {
    let events = rows.iter().any(|row| !row.events.is_empty());
    let mut grid = div().grid().grid_cols_max_content(2 + u16::from(events));
    for (index, row) in rows.iter().enumerate() {
        let cell = || table_cell(index);
        let name = format!("{} {}", row.season, row.operation);
        grid = grid
            .child(cell().border_r_1().child(box_text(name)))
            .when(events, |grid| {
                let mut names = div()
                    .flex()
                    .flex_col()
                    .py(px(EVENT_PAD))
                    .face(FONT_BODY, EVENT)
                    .text_color(TEXT_MUTED.solid())
                    .whitespace_nowrap();
                for event in row.events {
                    names = names.child(div().line_height(px(EVENT_LINE)).child(*event));
                }
                grid.child(cell().border_r_1().child(names))
            })
            .child(cell().justify_center().child(code_chip(row.build)));
    }
    panel().mb(px(BELOW)).child(grid)
}

fn option(
    name: &'static str,
    glyph: &'static [u8],
    checked: bool,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    let id = ElementId::from(name);
    let hover = motion::hover(&id, FAST, window, cx);
    let on = if checked { 1. } else { 0. };
    let on = motion::transition(sub(&id, "on"), on, FAST, EASE_IN_OUT, window, cx);
    let color = TEXT_MUTED.mix(TEXT, on.max(hover.amount));
    let lit = color.mix(Theme::get(cx).action, on);
    div()
        .id(id)
        .flex()
        .flex_grow_1()
        .items_center()
        .justify_center()
        .gap(px(7.))
        .min_h(px(30.))
        .px(px(8.))
        .bg(SURFACE.mix(SURFACE_2, hover.amount).solid())
        .face(FONT_BODY_SEMIBOLD, TEXT_UI)
        .line_height(px(17.))
        .text_color(color.solid())
        .map(|element| hover.follow(element))
        .debug_selector(move || name.to_owned())
        .child(icon(glyph, 16.).text_color(lit.solid()))
        .child(div().top(px(-1.)).child(name))
}

#[derive(Default)]
pub(super) struct Support {
    pub(super) year: usize,
}

impl Render for Support {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = panel()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(150.))
            .mb(px(BELOW))
            .p(px(8.));
        let mut tables = div().grid();
        for (index, (year, rows)) in years().enumerate() {
            let shown = index == self.year;
            let mark = if shown { Mark::Active } else { Mark::Idle };
            let id = ("support-year", index).into();
            let label = format!("Year {year}").into();
            let item = column_item(id, label, mark, true, window, cx);
            list = list.child(item.on_click(cx.listener(move |support, _, _, cx| {
                support.year = index;
                cx.notify();
            })));
            let place = div().col_start(1).row_start(1).flex().items_start();
            let seasons = season_rows(rows);
            tables = tables.child(place.when(!shown, Div::invisible).child(seasons));
        }
        let guide = GUIDE.into_iter().enumerate();
        let guide: Vec<_> = guide
            .map(|(index, step)| {
                inline(("guide", index), step, STEP, window, cx).into_any_element()
            })
            .collect();
        let launcher = Launcher::handle(cx);
        let [left, right] = OPTIONS.map(|(flag, name, glyph)| {
            let checked = launcher.read(cx).settings.flag(flag);
            let launcher = launcher.clone();
            option(name, glyph, checked, window, cx).on_click(move |_, _, cx| {
                launcher.update(cx, |launcher, cx| {
                    launcher.settings.set_flag(flag, !checked, cx)
                });
            })
        });
        let side = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .max_w(px(280.))
            .mb(px(BELOW))
            .child(step_box().child(steps(guide)))
            .child(
                segments()
                    .child(left.rounded_l(px(7.)))
                    .child(right.rounded_r(px(7.))),
            );
        let content = div()
            .flex()
            .flex_wrap()
            .items_start()
            .justify_between()
            .gap_x(px(GAP))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .gap_x(px(GAP))
                    .child(list)
                    .child(tables),
            )
            .child(side);
        let area = scroll("support", window, cx);
        area.area(div().size_full().child(content))
    }
}
