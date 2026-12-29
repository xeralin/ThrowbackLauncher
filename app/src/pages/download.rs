use std::rc::Rc;

use crate::ui::{frame, px, units};
use backend::manifest::SeasonEntry;
use gpui::{
    AnyElement, AppContext, Context, Corners, Div, ElementId, Entity, InteractiveElement,
    IntoElement, KeystrokeEvent, ObjectFit, ParentElement, Render, Resource, RetainAllImageCache,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Subscription, Window, canvas,
    container_query, div, fill, prelude::FluentBuilder,
};

use crate::assets;
use crate::model::Launcher;
use crate::shell;
use crate::ui::input::{Hooks, TextInput, text_field, typing};
use crate::ui::key_art::{WIDEST, backdrop};
use crate::ui::modal::covering;
use crate::ui::motion::{self, Bezier, EASE_IN_OUT, FAST, SLOW, sub};
use crate::ui::theme::{
    BLACK, BORDER, FONT_BODY, FONT_BODY_SEMIBOLD, FONT_DISPLAY_BOLD, ON_ART, REM, TEXT, TEXT_MUTED,
    Typeface,
};

const BANNER: f32 = 210.;
const TITLE: f32 = 1.9 * REM;
const TITLE_TOP: f32 = 89.;
const NOTE: f32 = 0.78 * REM;
const SEARCH_WIDTH: f32 = 200.;
const SEARCH_LENGTH: usize = 25;
const ZOOM: f32 = 0.04;
const ZOOM_EASE: Bezier = Bezier(0., 0., 0.58, 1.);
const VEIL: (f32, f32) = (0.32, 0.12);

pub struct DownloadPage {
    seasons: Vec<(SeasonEntry, String)>,
    search: Entity<TextInput>,
    art: Entity<RetainAllImageCache>,
    _subscriptions: [Subscription; 2],
}

fn title(content: impl Into<SharedString>) -> Div {
    div()
        .face(FONT_DISPLAY_BOLD, TITLE)
        .line_height(px(TITLE))
        .text_color(ON_ART.solid())
        .child(content.into())
}

fn picture(
    key: &str,
    zoom: f32,
    veil: f32,
    cache: &Entity<RetainAllImageCache>,
) -> impl IntoElement {
    let (key, cache) = (key.to_owned(), cache.clone());
    container_query(move |frame, window, cx| {
        let covering = frame.width.max(frame.height * WIDEST);
        let sharp = f32::from(covering) * window.scale_factor();
        let variants = [sharp, 0.].map(|width| {
            let path = Resource::Embedded(assets::key_art(&key, width));
            cache.update(cx, |cache, cx| cache.load(&path, window, cx))
        });
        let image = variants.into_iter().flatten().find_map(Result::ok);
        let grown = frame.map(|side| side * zoom);
        let shift = frame.map(|side| side * (1. - zoom) / 2.);
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                frame::rounded(bounds, window, |part, corners, window| {
                    let whole = image.as_ref().map_or(part, |image| {
                        ObjectFit::Cover.get_bounds(bounds, image.size(0))
                    });
                    let corners = if whole.intersect(&part) == part {
                        corners
                    } else {
                        Corners::default()
                    };
                    if let Some(image) = &image {
                        let image = image.clone();
                        let drawn = window.paint_image(part, whole, corners, image, 0, false);
                        drawn.ok();
                    } else {
                        window.paint_quad(fill(part, backdrop()).corner_radii(corners));
                    }
                    window.paint_quad(fill(part, BLACK.alpha(veil)).corner_radii(corners));
                });
            },
        )
        .absolute()
        .left(shift.width)
        .top(shift.height)
        .w(grown.width)
        .h(grown.height)
    })
}

impl DownloadPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let seasons = Launcher::handle(cx).read(cx).seasons();
        let seasons = seasons.into_iter().map(|season| {
            let edition = if season.hm_available {
                "heated metal hm"
            } else {
                ""
            };
            let words = format!("{} {} {edition}", season.code, season.name).to_lowercase();
            (season, words)
        });
        let search = cx.new(|cx| {
            let mut input = TextInput::new("", window, cx).placeholder("Search");
            input.hooks = Hooks {
                max_length: Some(SEARCH_LENGTH),
                revert: Some(Rc::new(|input, cx| input.set_text("", cx))),
                ..Hooks::default()
            };
            input
        });
        let page = cx.weak_entity();
        let subscriptions = [
            cx.observe(&search, |_, _, cx| cx.notify()),
            cx.intercept_keystrokes(move |event, window, cx| {
                page.update(cx, |page, cx| page.typed(event, window, cx))
                    .ok();
            }),
        ];
        Self {
            seasons: seasons.collect(),
            search,
            art: RetainAllImageCache::new(cx),
            _subscriptions: subscriptions,
        }
    }

    #[cfg(test)]
    pub fn searched(&self, cx: &gpui::App) -> String {
        self.search.read(cx).text().to_owned()
    }

    fn typed(&mut self, event: &KeystrokeEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let modifiers = keystroke.modifiers;
        let chord = modifiers.control || modifiers.alt || modifiers.platform;
        if chord || typing(window) || covering(window) || shell::season_open(cx) {
            return;
        }
        let filled = !self.search.read(cx).text().is_empty();
        let letter = keystroke.key_char.as_deref().filter(|text| {
            let mut letters = text.chars();
            letters
                .next()
                .is_some_and(|letter| !letter.is_control() && letter != ' ')
                && letters.next().is_none()
        });
        let handled = self.search.update(cx, |search, cx| {
            match (keystroke.key.as_str(), letter) {
                ("escape", _) if filled => search.set_text("", cx),
                ("backspace", _) if filled => search.pop(window, cx),
                (_, Some(letter)) => search.append(letter, window, cx),
                _ => return false,
            }
            true
        });
        if handled {
            cx.stop_propagation();
        }
    }

    pub fn tools(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let field = text_field(&self.search, window, cx).w(px(SEARCH_WIDTH));
        Some(field.into_any_element())
    }

    fn banner(
        &self,
        season: &SeasonEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = ElementId::Name(season.id.clone().into());
        let hover = motion::hover(&id, SLOW, window, cx);
        let lit = if hover.over { 1. } else { 0. };
        let veil = motion::transition(sub(&id, "veil"), lit, SLOW, EASE_IN_OUT, window, cx);
        let zoom = motion::transition(sub(&id, "zoom"), lit, FAST, ZOOM_EASE, window, cx);
        let zoom = if cx.reduce_motion() { 0. } else { zoom };
        div()
            .id(id)
            .absolute()
            .left_0()
            .right_0()
            .h(px(BANNER))
            .overflow_hidden()
            .map(|element| hover.follow(element))
            .on_click({
                let key = season.key.clone();
                move |_, window, cx| shell::open_season(&key, false, window, cx)
            })
            .child(picture(
                &season.key,
                1. + ZOOM * zoom,
                VEIL.0 + (VEIL.1 - VEIL.0) * veil,
                &self.art,
            ))
            .child(
                title(season.code.clone())
                    .absolute()
                    .top(px(TITLE_TOP))
                    .left(px(40.)),
            )
            .child(
                div()
                    .absolute()
                    .top(px(TITLE_TOP))
                    .left(px(112.))
                    .right(px(112.))
                    .flex()
                    .justify_center()
                    .child(title(season.name.clone())),
            )
    }

    fn nothing(query: &str) -> Div {
        div().flex().child(
            div()
                .flex()
                .max_w(px(640.))
                .rounded(px(8.))
                .border_1()
                .border_color(BORDER.solid())
                .px(px(0.6 * REM))
                .py(px(0.45 * REM))
                .face(FONT_BODY, NOTE)
                .line_height(px(1.45 * NOTE))
                .text_color(TEXT_MUTED.solid())
                .whitespace_nowrap()
                .child("No results for ")
                .child(
                    div()
                        .face(FONT_BODY_SEMIBOLD, NOTE)
                        .line_height(px(1.45 * NOTE))
                        .text_color(TEXT.solid())
                        .child(query.to_owned()),
                )
                .child("."),
        )
    }
}

impl Render for DownloadPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.search.read(cx).text().trim().to_lowercase();
        let shown: Vec<&SeasonEntry> = self
            .seasons
            .iter()
            .filter(|(_, words)| words.contains(&query))
            .map(|(season, _)| season)
            .collect();
        let pad = shell::page_pad(units(frame::area(window).size.width));
        if shown.is_empty() {
            return Self::nothing(self.search.read(cx).text().trim()).p(px(pad));
        }
        let top = shell::page_top(cx);
        let bottom = top + shell::page_size(window).height + px(2. * pad);
        let first = ((top / px(BANNER)) as usize).saturating_sub(1);
        let last = (bottom / px(BANNER)).ceil() as usize + 1;
        let height = BANNER * shown.len() as f32;
        let banners: Vec<_> = shown
            .into_iter()
            .enumerate()
            .skip(first)
            .take(last - first)
            .map(|(index, season)| {
                self.banner(season, window, cx)
                    .top(px(BANNER * index as f32))
            })
            .collect();
        div().h(px(height)).children(banners)
    }
}
