mod dialogs;
mod info;
mod manage;
mod menu;
mod playtime;

use std::path::PathBuf;

use crate::ui::{frame, px, units};
use backend::env::IS_WINDOWS;
use backend::manifest::SeasonEntry;
use backend::shears::Scan;
use gpui::{
    App, AppContext, Context, Div, Entity, FocusHandle, InteractiveElement, IntoElement,
    ParentElement, Pixels, Render, RetainAllImageCache, SharedString, Size, Styled, Subscription,
    Window, div, linear_color_stop, linear_gradient,
};

use crate::assets::HEATED_METAL_ART;
use crate::model::launch::{GameArgs, Installs};
use crate::model::{Edition, Launcher};
use crate::shell;
use crate::ui::Dismiss;
use crate::ui::key_art::{WIDEST, key_art};
use crate::ui::log_box::Log;
use crate::ui::modal::Modal;
use crate::ui::theme::BG;
use dialogs::Dialog;
pub use menu::SeasonMenu;

const FADE: (f32, f32) = (0.4, 0.96);
const FADE_BANDS: u8 = 24;

#[derive(Clone, PartialEq)]
struct Watched {
    playing: bool,
    running: bool,
    libraries: Vec<PathBuf>,
}

pub struct SeasonPage {
    launcher: Entity<Launcher>,
    season: SeasonEntry,
    hm: bool,
    art: Entity<RetainAllImageCache>,
    anchor: FocusHandle,
    installs: Installs,
    game_args: GameArgs,
    scans: bool,
    scan: Scan,
    log: Log,
    watched: Option<Watched>,
    renderers: bool,
    split: FocusHandle,
    console: bool,
    modal: Modal,
    dialog: Option<Dialog>,
    watch: Vec<Subscription>,
}

impl SeasonPage {
    pub fn new(key: &str, hm: bool, cx: &mut App) -> Option<Self> {
        let launcher = Launcher::handle(cx);
        let seasons = launcher.read(cx).seasons();
        let season = seasons.into_iter().find(|season| season.key == key)?;
        Some(Self {
            launcher,
            hm: hm && season.hm_available,
            season,
            art: RetainAllImageCache::new(cx),
            anchor: cx.focus_handle(),
            installs: Installs::default(),
            game_args: GameArgs::default(),
            scans: false,
            scan: Scan::default(),
            log: Log::default(),
            watched: None,
            renderers: false,
            split: cx.focus_handle(),
            console: false,
            modal: Modal::new(cx),
            dialog: None,
            watch: Vec::new(),
        })
    }

    pub fn key(&self) -> &str {
        &self.season.key
    }

    pub fn edition(&self) -> Edition {
        Edition {
            key: self.season.key.clone(),
            hm: self.hm,
        }
    }

    pub fn title(&self) -> SharedString {
        self.season.title(self.hm).into()
    }

    pub fn set_edition(&mut self, hm: bool, cx: &mut Context<Self>) {
        let hm = hm && self.season.hm_available;
        if hm != self.hm {
            self.hm = hm;
            self.game_args = self.launcher.read(cx).game_args(&self.season.key, hm);
        }
        cx.notify();
    }

    pub fn mount(self, window: &mut Window, cx: &mut App) -> Entity<Self> {
        let page = cx.new(|_| self);
        page.update(cx, |page, cx| {
            window.focus(&page.anchor, cx);
            page.scans = true;
            page.attach(window, cx);
        });
        page
    }

    fn attach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let launcher = self.launcher.clone();
        self.watch = vec![
            cx.observe_in(&launcher, window, |page, _, window, cx| {
                page.follow(window, cx)
            }),
            cx.subscribe_in(&launcher, window, Self::download_event),
            cx.subscribe_in(&launcher, window, Self::settings_event),
            cx.subscribe_in(&launcher, window, Self::shears_event),
            cx.subscribe_in(&launcher, window, Self::uninstall_event),
            cx.subscribe_in(&launcher, window, Self::cheat_engine_event),
            cx.observe_window_activation(window, |page, window, cx| {
                if window.is_window_active() {
                    page.revisit(cx);
                }
            }),
            cx.on_focus_lost(window, Self::focus_lost),
        ];
        self.revisit(cx);
        self.follow(window, cx);
    }

    fn revisit(&mut self, cx: &mut Context<Self>) {
        self.refresh(cx);
        if !IS_WINDOWS {
            self.launcher
                .update(cx, |launcher, cx| launcher.refresh_protons(cx));
        }
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let launcher = self.launcher.read(cx);
        self.installs = launcher.installs(&self.season.key);
        self.game_args = launcher.game_args(&self.season.key, self.hm);
        cx.notify();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload(cx);
        if self.scans {
            let key = self.season.key.clone();
            self.launcher
                .update(cx, |launcher, cx| launcher.scan_season(&key, cx));
        }
    }

    fn survey(&mut self, cx: &mut Context<Self>) {
        let launcher = self.launcher.read(cx);
        let flags = self.flags(launcher);
        let watched = Watched {
            playing: flags.playing_season,
            running: flags.running_season,
            libraries: launcher.settings.roots().to_vec(),
        };
        let Some(before) = self.watched.replace(watched.clone()) else {
            return;
        };
        if before == watched {
            return;
        }
        let mut roots = watched.libraries.iter();
        let added = roots.find(|root| !before.libraries.contains(root));
        if let (Some(Dialog::Download { library }), Some(added)) = (&mut self.dialog, added) {
            *library = added.to_string_lossy().into_owned().into();
        }
        self.refresh(cx);
    }

    fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.survey(cx);
        let launcher = self.launcher.read(cx);
        let flags = self.flags(launcher);
        let download = &launcher.download;
        if download
            .active()
            .is_some_and(|active| active.key == self.season.key)
        {
            self.log.follow(download.history());
        }
        let held = flags.downloading_season || flags.playing_season;
        let changing = matches!(self.dialog, Some(Dialog::Shears | Dialog::Uninstall { .. }));
        if held && changing {
            self.close(window, cx);
        }
        if self.dialog.is_some() && !self.modal.is_open() && self.ready(cx) {
            self.modal.open(window, cx);
        }
        cx.notify();
    }

    fn focus_lost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_open() {
            self.modal.focus(window, cx);
        }
    }

    fn dismiss(&mut self, _: &Dismiss, _: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.renderers) {
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn banner(&self, room: Size<Pixels>, pad: f32) -> Div {
        let (width, tall) = (units(room.width) + 2. * pad, units(room.height) + 2. * pad);
        let height = (width / 4.).clamp(200., 360.).min(0.4 * tall);
        let (name, ratio, focus) = if self.hm {
            (HEATED_METAL_ART, 2.5, 0.65)
        } else {
            (self.season.key.as_str(), WIDEST, 0.)
        };
        let full = (width / ratio).max(height);
        let art = key_art(name, false, 0., &self.art)
            .top(px((height - full) * focus))
            .h(px(full));
        div()
            .h(px(height))
            .overflow_hidden()
            .child(art)
            .child(fade())
    }
}

fn fade() -> Div {
    let shade = |band: u8| {
        let at = f32::from(band) / f32::from(FADE_BANDS);
        let share = ((at - FADE.0) / (FADE.1 - FADE.0)).clamp(0., 1.);
        BG.alpha(share * share * (3. - 2. * share))
    };
    let bands = (0..FADE_BANDS).map(|band| {
        div().flex_1().bg(linear_gradient(
            180.,
            linear_color_stop(shade(band), 0.),
            linear_color_stop(shade(band + 1), 1.),
        ))
    });
    div().absolute().inset_0().flex().flex_col().children(bands)
}

impl Render for SeasonPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.renderers && !self.split.contains_focused(window, cx) {
            self.renderers = false;
        }
        let room = shell::page_size(window);
        let pad = shell::page_pad(units(frame::area(window).size.width));
        div()
            .track_focus(&self.anchor)
            .on_action(cx.listener(Self::dismiss))
            .child(self.banner(room, pad))
            .child(
                div()
                    .px(px(pad))
                    .pb(px(pad))
                    .child(self.manage(window, cx))
                    .child(self.info(room.width, window, cx)),
            )
            .children(self.dialog(window, cx))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use backend::env::Paths;
    use backend::manifest;
    use backend::settings::Settings;
    use gpui::{TestAppContext, VisualTestContext};
    use tempfile::TempDir;

    use super::*;
    use crate::model::download::{Downloader, State};
    use crate::ui::testing::click;

    const KEY: &str = "Y5S3_ShadowLegacy";

    fn open<'a>(
        key: &str,
        download: Downloader,
        cx: &'a mut TestAppContext,
    ) -> (TempDir, Entity<SeasonPage>, &'a mut VisualTestContext) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("asset"), dir.path().join("data"));
        fs::create_dir_all(&paths.data_root).unwrap();
        fs::write(
            paths.settings_file(),
            "[settings]\nreduce_motion = true\ndiscord_rpc = false\n",
        )
        .unwrap();
        cx.update(|cx| {
            crate::init(cx);
            let store = Settings::load(&paths).unwrap();
            let mut launcher = Launcher::new(paths, store, manifest::downloads());
            launcher.download = download;
            launcher.init(cx);
        });
        let (page, cx) = cx.add_window_view(|_, cx| SeasonPage::new(key, false, cx).unwrap());
        (dir, page, cx)
    }

    #[gpui::test]
    fn the_switch_shows_the_other_edition_where_there_is_one(cx: &mut TestAppContext) {
        let (_dir, page, cx) = open(KEY, Downloader::default(), cx);
        for (label, hm) in [("Heated Metal", true), ("Throwback", false)] {
            click(cx, label);
            assert_eq!(page.read_with(cx, |page, _| page.edition().hm), hm);
        }
        let (_dir, _page, cx) = open("Y5S2_SteelWave", Downloader::default(), cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("Heated Metal").is_none());
    }

    #[gpui::test]
    fn the_console_opens_and_closes_with_its_arrow(cx: &mut TestAppContext) {
        let (_dir, _page, cx) = open(KEY, Downloader::downloading(KEY, false), cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("console").is_none());
        for shown in [true, false] {
            click(cx, "console-arrow");
            cx.update(|window, cx| window.draw(cx).clear(cx));
            assert_eq!(cx.debug_bounds("console").is_some(), shown);
        }
        let (_dir, page, cx) = open(KEY, Downloader::default(), cx);
        page.update(cx, |page, _| page.log.push("Disconnected from Steam"));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("console-arrow").is_none());
    }

    #[gpui::test]
    fn the_console_arrow_hangs_on_the_button_of_the_transfer(cx: &mut TestAppContext) {
        for (state, verifying, installed, label) in [
            (State::Preparing, false, false, "Pause"),
            (State::Downloading, false, false, "Pause"),
            (State::Downloading, true, true, "Cancel"),
            (State::Paused, false, false, "Continue"),
            (State::Failed, false, false, "Download"),
            (State::Failed, true, true, "Verify"),
        ] {
            let edition = Edition {
                key: KEY.into(),
                hm: false,
            };
            let download = Downloader::with(state, Some(edition), verifying, Vec::new());
            let (_dir, page, cx) = open(KEY, download, cx);
            page.update(cx, |page, _| {
                page.installs.tb.installed = installed;
                page.log.push("Connecting to Steam3...");
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let button = cx.debug_bounds(label).expect(label);
            let arrow = cx.debug_bounds("console-arrow").expect(label);
            assert_eq!(arrow.left() - button.right(), px(4.), "{label}");
            assert_eq!(
                (arrow.top(), arrow.bottom()),
                (button.top(), button.bottom())
            );
        }
    }
}
