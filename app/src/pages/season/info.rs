use std::borrow::Cow;

use crate::ui::{DATE_FORMAT, px, units};
use backend::env::IS_WINDOWS;
use gpui::{
    AnyElement, App, Context, Div, IntoElement, ObjectFit, ParentElement, Pixels, SharedString,
    Styled, StyledImage, Window, div, img, prelude::FluentBuilder,
};
use jiff::Timestamp;

use super::SeasonPage;
use crate::data::liberator_builds::events;
use crate::data::season_info::{self, Map, Operator};
use crate::ui::key_art::shade;
use crate::ui::kit::{box_text, code_chip, panel, truncate};
use crate::ui::prose::{Prose, inline};
use crate::ui::tabs::segments;
use crate::ui::theme::{
    BORDER, FONT_BODY, FONT_DISPLAY_BOLD, ON_ART, REM, SURFACE, SURFACE_2, TEXT, TEXT_MUTED,
    TEXT_UI, Typeface,
};

const REPOSITORY: &str =
    "R6S **SDK** by [DataCluster0](https://github.com/DataCluster0/HeatedMetal)";
const REDISTRIBUTABLE: &str =
    "Install the latest [Visual C++ Redistributable](https://aka.ms/vc14/vc_redist.x64.exe)";
const ARCHIVE: &str = "Get `Unstable.7z` from [`#indev-releases`](https://discord.gg/7mR9VxBxWd)";
const SIDE: f32 = 260.;
const CARD: f32 = 72.;
const CARD_WIDTH: f32 = 280.;
const CARD_GAP: f32 = 12.;
const NAME: f32 = 0.95 * REM;

const ROW: Prose = Prose {
    size: 0.78 * REM,
    line: 14.,
    code: 0.68 * REM,
};
const GADGET: Prose = Prose {
    size: TEXT_UI,
    line: 1.375 * TEXT_UI,
    code: 0.85 * TEXT_UI,
};

fn name(content: impl IntoElement) -> Div {
    div()
        .face(FONT_DISPLAY_BOLD, NAME)
        .line_height(px(19.))
        .text_color(TEXT.solid())
        .child(content)
}

fn operator(index: usize, operator: &Operator, window: &mut Window, cx: &mut App) -> Div {
    let gadget = format!("**{}** — {}", operator.gadget_name, operator.gadget_desc);
    panel()
        .flex()
        .min_h(px(CARD))
        .child(
            div()
                .flex_none()
                .w(px(48.))
                .rounded_l(px(7.))
                .border_r_1()
                .border_color(BORDER.solid())
                .bg(SURFACE_2.solid())
                .child(
                    img(SharedString::from(operator.picture()))
                        .absolute()
                        .size_full()
                        .rounded_l(px(7.))
                        .object_fit(ObjectFit::Cover),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .justify_center()
                .gap(px(4.))
                .px(px(12.))
                .py(px(4.))
                .child(name(truncate(operator.name)))
                .child(
                    inline(("gadget", index), &gadget, GADGET, window, cx)
                        .min_h(px(2.75 * TEXT_UI)),
                ),
        )
}

fn map(map: &Map) -> Div {
    div()
        .min_h(px(CARD))
        .rounded(px(8.))
        .border_1()
        .border_color(BORDER.solid())
        .bg(SURFACE_2.solid())
        .child(
            img(SharedString::from(map.picture()))
                .absolute()
                .size_full()
                .rounded(px(7.))
                .object_fit(ObjectFit::Cover),
        )
        .child(shade(7.))
        .child(
            name(map.name)
                .text_color(ON_ART.solid())
                .absolute()
                .left(px(12.))
                .bottom(px(8.)),
        )
}

fn list(
    id: &'static str,
    rows: &[Cow<'static, str>],
    window: &mut Window,
    cx: &mut App,
) -> Option<Div> {
    if rows.is_empty() {
        return None;
    }
    let mut list = panel();
    for (index, row) in rows.iter().enumerate() {
        list = list.child(
            inline((id, index), row, ROW, window, cx)
                .px(px(0.6 * REM))
                .py(px(8.))
                .when(index > 0, |row| {
                    row.border_t_1().border_color(BORDER.solid())
                }),
        );
    }
    Some(list)
}

fn cell(content: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .px(px(0.6 * REM))
        .bg(SURFACE.solid())
        .child(content)
}

fn built(stamp: u32) -> Option<String> {
    let built = Timestamp::from_second(i64::from(stamp)).ok()?;
    Some(built.strftime(DATE_FORMAT).to_string())
}

fn occasions(names: &[&str]) -> Option<Cow<'static, str>> {
    let noun = match names.len() {
        0 => return None,
        1 => "event",
        _ => "events",
    };
    let names: Vec<String> = names.iter().map(|name| format!("**{name}**")).collect();
    Some(format!("{} {noun}", names.join(" and ")).into())
}

impl SeasonPage {
    pub(super) fn info(&self, room: Pixels, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let Some(entry) = season_info::entry(&self.season.key) else {
            return div();
        };
        let season = &self.season;
        let mut cards: Vec<AnyElement> = Vec::new();
        type Rows = Vec<Cow<'static, str>>;
        let (highlights, requirements): (Rows, Rows) = if self.hm {
            let scripting = if season.hm_beta {
                "**Lua** scripting language and in-game map editor"
            } else {
                "**Quirrel** scripting language and in-game map editor"
            };
            let overlays = if IS_WINDOWS {
                "Disable external overlays like **Overwolf**"
            } else {
                "Disable external overlays"
            };
            let requirements = [
                IS_WINDOWS.then_some(REDISTRIBUTABLE),
                (season.key == "Y5S3_ShadowLegacy")
                    .then_some("Set in-game textures to Medium or above"),
                Some(overlays),
                season.hm_beta.then_some(ARCHIVE),
            ];
            (
                vec![
                    REPOSITORY.into(),
                    scripting.into(),
                    "Unrestricted **Unlock All** and weapon inspection".into(),
                ],
                requirements.into_iter().flatten().map(Cow::from).collect(),
            )
        } else {
            for (index, card) in entry.operators.iter().enumerate() {
                cards.push(operator(index, card, window, cx).into_any_element());
            }
            cards.extend(entry.maps.iter().map(|card| map(card).into_any_element()));
            let rows = entry.highlights.iter().map(|row| Cow::from(*row));
            (
                rows.chain(occasions(events(&season.build))).collect(),
                Vec::new(),
            )
        };
        let lists = [
            list("highlight", &highlights, window, cx),
            list("requirement", &requirements, window, cx),
        ];
        let lists = lists.into_iter().flatten();
        let grid = |width: f32| {
            let columns = ((width + CARD_GAP) / (CARD_WIDTH + CARD_GAP)).floor();
            div()
                .grid()
                .grid_cols(columns.max(1.) as u16)
                .gap(px(CARD_GAP))
        };
        if cards.is_empty() {
            let lists = grid(units(room)).items_start().children(lists);
            return lists.mt(px(16.));
        }
        let cards = grid(units(room) - SIDE - 16.).children(cards);
        div()
            .flex()
            .items_start()
            .gap(px(16.))
            .mt(px(16.))
            .child(cards.flex_1().min_w_0())
            .child(div().flex_none().w(px(SIDE)).children(lists))
    }

    pub(super) fn facts(&self) -> Option<Div> {
        let entry = season_info::entry(&self.season.key)?;
        let season = &self.season;
        let stamp = self.installs.hm.built.filter(|stamp| *stamp > 0);
        let date = stamp.filter(|_| self.hm && season.hm_beta).and_then(built);
        let release = date.map_or(entry.release.into(), SharedString::from);
        let size = div()
            .face(FONT_BODY, ROW.size)
            .line_height(px(ROW.line))
            .text_color(TEXT_MUTED.solid())
            .whitespace_nowrap()
            .child(format!("{} GB", season.size_gb));
        let facts = segments()
            .h(px(32.))
            .child(cell(box_text(release).top(px(1.))).rounded_l(px(7.)))
            .child(cell(size).when(season.build.is_empty(), |cell| cell.rounded_r(px(7.))))
            .when(!season.build.is_empty(), |facts| {
                facts.child(cell(code_chip(season.build.clone())).rounded_r(px(7.)))
            });
        Some(facts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_close_the_highlights_as_one_row() {
        assert_eq!(occasions(&[]), None);
        assert_eq!(
            occasions(&["Sugar Fright"]).as_deref(),
            Some("**Sugar Fright** event")
        );
        assert_eq!(
            occasions(&["Showdown", "Doktor's Curse"]).as_deref(),
            Some("**Showdown** and **Doktor's Curse** events")
        );
    }

    #[test]
    fn a_heated_metal_build_is_dated_in_utc() {
        assert_eq!(built(1_599_696_000).as_deref(), Some("Sep 10, 2020"));
        assert_eq!(built(1_599_782_399).as_deref(), Some("Sep 10, 2020"));
        assert_eq!(built(1_704_067_200).as_deref(), Some("Jan 1, 2024"));
    }
}
