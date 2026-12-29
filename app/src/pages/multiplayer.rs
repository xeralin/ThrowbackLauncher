use std::collections::HashMap;
use std::rc::Rc;

use backend::multiplayer::{
    Applicant, CODE_LIMIT, Key, Link, NETWORKS, Network, Player, Request, View,
};
use gpui::{
    AnyElement, App, AppContext, ClipboardItem, Context, Deferred, Div, Entity, Hsla,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Subscription, Svg, Window, div, prelude::FluentBuilder,
};

use crate::model::Launcher;
use crate::shell::{self, Page, page_size};
use crate::ui::button::{
    ICON_BUTTON, copy_button, icon_button, primary, refresh_button, secondary,
};
use crate::ui::icon::{CHECK, CROSS, GLOBE, GLOBE_OFF, JOIN, LOCK, PLUS, REMOVE, UNLOCK, icon};
use crate::ui::input::{FIELD_PAD, TextInput, text_field};
use crate::ui::kit::{
    box_text, column, disable, field, icon_box, inert, panel, ring, sections, table_cell, truncate,
};
use crate::ui::modal::Modal;
use crate::ui::motion::{self, FAST};
use crate::ui::prose::{BODY, inline};
use crate::ui::scroll::scroll;
use crate::ui::switch::{SWITCH, switch};
use crate::ui::theme::{
    BORDER, BRAND, FONT_DISPLAY_BOLD, FONT_MONO, REM, SUCCESS, SURFACE_2, Srgb, TEXT, TEXT_MUTED,
    TEXT_UI, Typeface, WHITE,
};
use crate::ui::{frame, px, units};

const CHIP: f32 = 28.;
const CHIP_GAP: f32 = 6.;
const MARK: f32 = 14.;

fn clean_code(raw: &str) -> String {
    let symbols = raw.chars().filter(char::is_ascii_alphanumeric);
    symbols.take(CODE_LIMIT).collect()
}

fn color(link: Link) -> Hsla {
    match link {
        Link::Direct | Link::Relayed => SUCCESS.solid(),
        Link::Blocked | Link::Apart | Link::Offline => TEXT_MUTED.solid(),
    }
}

fn standing(link: Option<Link>, online: bool) -> Link {
    match link {
        Some(link) => link,
        None if online => Link::Direct,
        None => Link::Offline,
    }
}

fn globe(link: Link) -> Svg {
    let glyph = match link {
        Link::Offline => GLOBE_OFF,
        _ => GLOBE,
    };
    icon(glyph, MARK).text_color(color(link))
}

#[derive(Clone, Copy)]
enum Seat<'a> {
    Player(&'a Player),
    Coming(&'a Applicant),
    Asking(&'a Applicant),
}

impl Seat<'_> {
    fn name(&self) -> &str {
        match self {
            Self::Player(player) => &player.name,
            Self::Coming(applicant) | Self::Asking(applicant) => &applicant.name,
        }
    }

    fn identity(&self) -> Key {
        match self {
            Self::Player(player) => player.identity,
            Self::Coming(applicant) | Self::Asking(applicant) => applicant.identity,
        }
    }
}

fn seats(network: &Network) -> Vec<Seat<'_>> {
    let coming = network.accepted.iter().map(Seat::Coming);
    let players = network.players.iter().map(Seat::Player);
    let mut seats: Vec<Seat> = players.chain(coming).collect();
    if let Some((_, rest)) = seats.split_first_mut() {
        rest.sort_by_cached_key(|seat| seat.name().to_lowercase());
    }
    seats.extend(network.applicants.iter().map(Seat::Asking));
    seats
}

fn has_room(view: &View) -> bool {
    view.networks.len() + usize::from(view.joining.is_some()) < NETWORKS
}

fn columns(viewport: f32) -> u16 {
    if viewport >= 700. { 2 } else { 1 }
}

fn lock_glyph(locked: bool) -> &'static [u8] {
    if locked { LOCK } else { UNLOCK }
}

fn tag(key: &Key) -> String {
    let [a, b, c, d, ..] = key.0;
    let value = u32::from_be_bytes([a, b, c, d]) % 10_000;
    format!("#{value:04}")
}

fn tagged(name: &str, key: &Key) -> Div {
    let tag = box_text(tag(key)).text_color(TEXT_MUTED.solid());
    let name = box_text(name.to_owned());
    div().flex().gap(px(4.)).child(name).child(tag)
}

fn code_text(code: &str) -> Div {
    div()
        .face(FONT_MONO, TEXT_UI)
        .text_color(TEXT.solid())
        .pt(px(1.))
        .child(code.to_owned())
}

fn chips() -> Div {
    div()
        .flex()
        .flex_wrap()
        .gap(px(CHIP_GAP))
        .p(px(CHIP_GAP))
        .border_t_1()
        .border_color(BORDER.solid())
}

fn chip(content: Div) -> Div {
    div()
        .flex()
        .items_center()
        .h(px(CHIP))
        .rounded(px(6.))
        .border_1()
        .border_color(BORDER.solid())
        .bg(SURFACE_2.solid())
        .child(content.px(px(8.)))
}

fn chip_cell(width: f32) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .w(px(width))
        .h_full()
        .border_l_1()
        .border_color(BORDER.solid())
}

#[derive(Clone, Copy, PartialEq)]
enum Dialog {
    Power,
    Delete(Key),
    Join,
}

pub struct MultiplayerPage {
    launcher: Entity<Launcher>,
    code: Entity<TextInput>,
    renewed: HashMap<Key, usize>,
    dialog: Option<Dialog>,
    joining: bool,
    asked: bool,
    modal: Modal,
    _subscriptions: [Subscription; 2],
}

impl MultiplayerPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let launcher = Launcher::handle(cx);
        let code = cx.new(|cx| {
            let mut input = TextInput::new("", window, cx).placeholder("Invite code");
            input.hooks.filter = Some(Rc::new(clean_code));
            input
        });
        let subscriptions = [
            cx.observe_in(&launcher, window, |page, _, window, cx| {
                page.settle(window, cx)
            }),
            cx.observe(&code, |_, _, cx| cx.notify()),
        ];
        let mut page = Self {
            launcher,
            code,
            renewed: HashMap::new(),
            dialog: None,
            joining: false,
            asked: false,
            modal: Modal::new(cx),
            _subscriptions: subscriptions,
        };
        page.settle(window, cx);
        page
    }

    fn settle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let launcher = self.launcher.read(cx);
        let view = launcher.multiplayer.view();
        let (joining, online) = (view.joining.is_some(), view.online);
        let asks = launcher.multiplayer_asks();
        let started = !self.joining && joining;
        self.joining = joining;
        if started {
            self.code.update(cx, |input, cx| input.set_text("", cx));
        }
        if !online && self.code.read(cx).focus_handle().is_focused(window) {
            self.modal.focus(window, cx);
        }
        if started && self.dialog == Some(Dialog::Join) {
            self.close(window, cx);
        }
        if asks && !self.asked {
            self.ask(Dialog::Power, window, cx);
        }
        self.asked = asks;
        cx.notify();
    }

    fn ask(&mut self, dialog: Dialog, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog = Some(dialog);
        self.modal.open(window, cx);
        let view = self.launcher.read(cx).multiplayer.view();
        if dialog == Dialog::Join && view.online {
            let typing = self.code.read(cx).focus_handle().clone();
            window.focus(&typing, cx);
        }
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dialog = None;
        self.modal.close(window, cx);
        cx.notify();
    }

    fn opener(&self, button: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        let full = !has_room(self.launcher.read(cx).multiplayer.view());
        button
            .on_click(cx.listener(|page, _, window, cx| page.ask(Dialog::Join, window, cx)))
            .when(self.joining || full, disable)
    }

    fn creator(
        &self,
        button: Stateful<Div>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let multiplayer = &self.launcher.read(cx).multiplayer;
        let (full, creating) = (!has_room(multiplayer.view()), multiplayer.creating());
        button
            .on_click(cx.listener(|page, _, _, cx| page.create(cx)))
            .when(creating, |button| button.opacity(motion::pulse(window, cx)))
            .when(full, disable)
    }

    pub fn tools(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let view = self.launcher.read(cx).multiplayer.view();
        if self.asked || (view.networks.is_empty() && view.joining.is_none()) {
            return None;
        }
        let create = icon_button("multiplayer-create", PLUS, window, cx);
        let join = icon_button("multiplayer-join", JOIN, window, cx);
        let tools = icon_box()
            .bg(SURFACE_2.solid())
            .child(self.creator(create, window, cx))
            .child(self.opener(join, cx));
        Some(tools.into_any_element())
    }

    fn enter(&mut self, cx: &mut Context<Self>) {
        let code = self.code.read(cx).text().to_owned();
        let ready = {
            let view = self.launcher.read(cx).multiplayer.view();
            view.online && view.joining.is_none()
        };
        if code.is_empty() || !ready {
            return;
        }
        self.launcher
            .update(cx, |launcher, cx| launcher.enter_code(&code, cx));
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        let multiplayer = &self.launcher.read(cx).multiplayer;
        if has_room(multiplayer.view()) && !multiplayer.creating() {
            self.act(Request::Create, cx);
        }
    }

    fn renew(&mut self, network: Key, cx: &mut Context<Self>) {
        *self.renewed.entry(network).or_default() += 1;
        self.act(Request::Renew(network), cx);
    }

    fn act(&mut self, request: Request, cx: &mut Context<Self>) {
        self.launcher
            .update(cx, |launcher, cx| launcher.send_multiplayer(request, cx));
        cx.notify();
    }

    fn networks(&self, view: &View, window: &mut Window, cx: &mut Context<Self>) -> Vec<Div> {
        let tool = || {
            table_cell(0)
                .flex_none()
                .w(px(ICON_BUTTON + 8.))
                .px_0()
                .justify_center()
                .border_l_1()
        };
        let last = || {
            table_cell(0)
                .flex_none()
                .px(px(10.))
                .justify_center()
                .border_l_1()
        };
        let mut cards = Vec::new();
        for network in &view.networks {
            let (key, on, locked) = (network.key, network.on, network.locked);
            let (online, crowded) = (view.online && on, network.players.len() > 1);
            let mut tools: Vec<AnyElement> = Vec::new();
            if network.own {
                let renew = self.renew_button(key, online, window, cx);
                tools.push(renew.into_any_element());
            }
            if let Some(code) = &network.code {
                let copy = self.copy_button(key, code, online, window, cx);
                tools.push(copy.into_any_element());
            }
            if network.own {
                let lock = self.lock_button(key, locked, window, cx);
                let lock = lock.when(!on, disable);
                let delete = self.delete_button(key, crowded, window, cx);
                tools.extend([lock, delete].map(IntoElement::into_any_element));
            } else {
                let lock = icon(lock_glyph(locked), 16.).text_color(TEXT_MUTED.solid());
                let leave = self.leave_button(key, window, cx);
                tools.push(lock.opacity(0.4).into_any_element());
                tools.push(leave.into_any_element());
            }
            let code = network.code.as_deref().map(code_text);
            let code = code.map(|code| code.when(!online, |text| text.opacity(0.4)));
            let launcher = self.launcher.clone();
            let toggle = switch(
                SharedString::from(format!("multiplayer-switch-{key}")),
                on,
                move |on, _, cx| {
                    let switched = Request::Switch(key, on);
                    launcher.update(cx, |launcher, cx| launcher.send_multiplayer(switched, cx));
                },
                window,
                cx,
            );
            let head = div()
                .flex()
                .child(table_cell(0).flex_1().children(code))
                .children(tools.into_iter().map(|button| tool().child(button)))
                .child(last().child(toggle));
            let players = self.players(network, online, window, cx);
            cards.push(panel().child(head).child(players));
        }
        if let Some(code) = &view.joining {
            let code = code_text(code).opacity(0.4);
            let cancel = icon_button("multiplayer-cancel", CROSS, window, cx)
                .on_click(cx.listener(|page, _, _, cx| page.act(Request::Cancel, cx)));
            let wait = div()
                .w(px(SWITCH))
                .flex()
                .justify_center()
                .child(ring(16., window, cx));
            let head = div()
                .flex()
                .child(table_cell(0).flex_1().min_w_0().child(code))
                .child(tool().child(cancel))
                .child(last().child(wait));
            cards.push(panel().child(head));
        }
        cards
    }

    fn copy_button(
        &self,
        key: Key,
        code: &str,
        online: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let copied = code.to_owned();
        let copy = move |_: &mut Window, cx: &mut App| {
            cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
            true
        };
        let id = SharedString::from(format!("multiplayer-copy-{key}"));
        copy_button(id, copy, window, cx).when(!online, disable)
    }

    fn renew_button(
        &self,
        key: Key,
        online: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let serial = self.renewed.get(&key).copied().unwrap_or_default();
        refresh_button(format!("multiplayer-renew-{key}"), serial, window, cx)
            .on_click(cx.listener(move |page, _, _, cx| page.renew(key, cx)))
            .when(!online, disable)
    }

    fn lock_button(
        &self,
        key: Key,
        locked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = SharedString::from(format!("multiplayer-lock-{key}"));
        icon_button(id, lock_glyph(locked), window, cx)
            .on_click(cx.listener(move |page, _, _, cx| page.act(Request::Lock(key, !locked), cx)))
    }

    fn delete_button(
        &self,
        key: Key,
        crowded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = SharedString::from(format!("multiplayer-delete-{key}"));
        icon_button(id, REMOVE, window, cx).on_click(cx.listener(move |page, _, window, cx| {
            match crowded {
                true => page.ask(Dialog::Delete(key), window, cx),
                false => page.act(Request::Delete(key), cx),
            }
        }))
    }

    fn leave_button(&self, key: Key, window: &mut Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let id = SharedString::from(format!("multiplayer-leave-{key}"));
        icon_button(id, CROSS, window, cx)
            .on_click(cx.listener(move |page, _, _, cx| page.act(Request::Leave(key), cx)))
    }

    fn power_dialog(&self, window: &mut Window, cx: &mut Context<Self>) -> Deferred {
        let on = window.handler_for(&cx.entity(), |page, window, cx| {
            page.close(window, cx);
            page.launcher
                .update(cx, |launcher, cx| launcher.turn_on_multiplayer(cx));
        });
        let home = window.handler_for(&cx.entity(), |page, window, cx| {
            page.close(window, cx);
            shell::navigate(Page::Home, window, cx);
        });
        let ask = if cfg!(windows) {
            "Multiplayer uses a virtual network adapter that requires administrator privileges to set up. It connects players to each other without a server and encrypts all traffic end to end."
        } else {
            "Multiplayer uses a virtual network adapter. It connects players to each other without a server and encrypts all traffic end to end."
        };
        self.modal
            .sheet(inline("multiplayer-power-ask", ask, BODY, window, cx))
            .title("Set up Multiplayer")
            .confirm("Set up", false, on, home)
            .show(window, cx)
    }

    fn delete_dialog(&self, window: &mut Window, cx: &mut Context<Self>) -> Deferred {
        let delete = window.handler_for(&cx.entity(), |page, window, cx| {
            let deleting = page.dialog;
            page.close(window, cx);
            if let Some(Dialog::Delete(network)) = deleting {
                page.act(Request::Delete(network), cx);
            }
        });
        let keep = window.handler_for(&cx.entity(), Self::close);
        let ask = "This permanently deletes the network.";
        self.modal
            .sheet(inline("multiplayer-delete-ask", ask, BODY, window, cx))
            .title("Delete network")
            .confirm("Delete", false, delete, keep)
            .without_enter()
            .show(window, cx)
    }

    fn players(
        &self,
        network: &Network,
        online: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let (key, own, on) = (network.key, network.own, network.on);
        let mut list = chips();
        for seat in seats(network) {
            let identity = seat.identity();
            let mark = match seat {
                Seat::Player(player) => {
                    Some(globe(standing(player.link, online)).into_any_element())
                }
                Seat::Coming(_) => Some(ring(MARK, window, cx).into_any_element()),
                Seat::Asking(_) => None,
            };
            let label = div()
                .flex()
                .items_center()
                .gap(px(6.))
                .children(mark)
                .child(tagged(seat.name(), &identity));
            let mut entry = chip(label).when(!on, |entry| entry.opacity(0.4));
            match seat {
                Seat::Player(player) if own && player.link.is_some() => {
                    let id = format!("multiplayer-remove-{key}-{identity}");
                    let request = Request::Remove(key, identity);
                    let remove = self.chip_button(id, CROSS, BRAND, request, window, cx);
                    entry = entry.child(remove.rounded_r(px(5.)).when(!on, inert));
                }
                Seat::Asking(_) => {
                    let check = self.answer(key, identity, true, window, cx);
                    let cross = self.answer(key, identity, false, window, cx);
                    entry = entry.child(check).child(cross.rounded_r(px(5.)));
                }
                _ => {}
            }
            list = list.child(entry);
        }
        list
    }

    fn answer(
        &self,
        network: Key,
        identity: Key,
        accept: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let (verb, glyph, tint) = match accept {
            true => ("accept", CHECK, SUCCESS.srgb()),
            false => ("decline", CROSS, BRAND),
        };
        let id = format!("multiplayer-{verb}-{network}-{identity}");
        let decide = Request::Decide(network, identity, accept);
        self.chip_button(id, glyph, tint, decide, window, cx)
    }

    fn chip_button(
        &self,
        id: String,
        glyph: &'static [u8],
        tint: Srgb,
        request: Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = SharedString::from(id);
        let hover = motion::hover(&id.clone().into(), FAST, window, cx);
        let fill = hover.amount;
        chip_cell(CHIP)
            .id(id)
            .bg(tint.alpha(fill))
            .map(|element| hover.follow(element))
            .child(icon(glyph, 16.).text_color(TEXT_MUTED.mix(WHITE, fill).solid()))
            .on_click(cx.listener(move |page, _, _, cx| page.act(request.clone(), cx)))
    }

    fn join_dialog(&self, view: &View, window: &mut Window, cx: &mut Context<Self>) -> Deferred {
        let cancel = secondary("multiplayer-join-cancel", "Cancel", window, cx)
            .on_click(cx.listener(|page, _, window, cx| page.close(window, cx)));
        let join = primary("multiplayer-join-confirm", "Join", window, cx);
        let typed = !self.code.read(cx).text().is_empty();
        let join = match view.online && typed {
            true => join.on_click(cx.listener(|page, _, _, cx| page.enter(cx))),
            false => disable(join),
        };
        let body = match view.online {
            true => text_field(&self.code, window, cx).into_any_element(),
            false => field()
                .pl(px(FIELD_PAD))
                .pt(px(1.))
                .text_color(TEXT_MUTED.solid())
                .child(truncate("No network connection"))
                .into_any_element(),
        };
        self.modal
            .sheet(body)
            .title("Join network")
            .footer([cancel, join])
            .form()
            .on_close(window.handler_for(&cx.entity(), Self::close))
            .on_confirm(window.handler_for(&cx.entity(), |page, _, cx| page.enter(cx)))
            .show(window, cx)
    }

    fn empty(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let create = primary("multiplayer-empty-create", "Create network", window, cx);
        let join = secondary("multiplayer-empty-join", "Join network", window, cx);
        div()
            .flex()
            .flex_col()
            .items_center()
            .pt(0.12 * frame::area(window).size.height)
            .child(
                div()
                    .face(FONT_DISPLAY_BOLD, 1.9 * REM)
                    .child("No networks yet"),
            )
            .child(
                div()
                    .mt(px(24.))
                    .flex()
                    .gap(px(8.))
                    .child(self.creator(create, window, cx))
                    .child(self.opener(join, cx)),
            )
    }
}

impl Render for MultiplayerPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = self.launcher.read(cx).multiplayer.view().clone();
        let room = page_size(window);
        let open = self.dialog.filter(|_| self.modal.is_open());
        let dialog = open.map(|dialog| match dialog {
            Dialog::Power => self.power_dialog(window, cx),
            Dialog::Delete(_) => self.delete_dialog(window, cx),
            Dialog::Join => self.join_dialog(&view, window, cx),
        });
        if self.asked {
            return div().w_full().h(room.height).children(dialog);
        }
        let body = match view.networks.is_empty() && view.joining.is_none() {
            true => self.empty(window, cx),
            false => {
                let viewport = units(frame::area(window).size.width);
                let count = columns(viewport);
                let mut stacks: Vec<Vec<Div>> = (0..count).map(|_| Vec::new()).collect();
                for (index, card) in self.networks(&view, window, cx).into_iter().enumerate() {
                    stacks[index % usize::from(count)].push(card);
                }
                let stacks = stacks.into_iter().map(|stack| column().children(stack));
                sections(count).children(stacks)
            }
        };
        let area = scroll("multiplayer-panel", window, cx);
        let body = area.area(div().size_full().child(body));
        div().w_full().h(room.height).child(body).children(dialog)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(fill: &str) -> Key {
        Key::parse(&fill.repeat(32)).unwrap()
    }

    fn player(fill: &str, name: &str, link: Option<Link>) -> Player {
        Player {
            identity: key(fill),
            name: name.to_owned(),
            link,
        }
    }

    fn network(fill: &str, players: Vec<Player>) -> Network {
        Network {
            key: key(fill),
            own: false,
            code: None,
            locked: false,
            on: true,
            players,
            applicants: Vec::new(),
            accepted: Vec::new(),
        }
    }

    #[test]
    fn a_tag_is_four_digits_taken_from_the_key() {
        let starting = |bytes: [u8; 4]| {
            let mut key = key("00");
            key.0[..4].copy_from_slice(&bytes);
            tag(&key)
        };
        assert_eq!(starting([0, 0, 0, 5]), "#0005");
        assert_eq!(starting([0x12, 0x34, 0x56, 0x78]), "#9896");
        assert_eq!(starting([0xff; 4]), "#7295");
    }

    #[test]
    fn pasted_codes_lose_everything_but_their_symbols() {
        assert_eq!(clean_code(" 3n8M-2k7q\n"), "3n8M2k7q");
        assert_eq!(clean_code("-- "), "");
        assert_eq!(clean_code(&"a-".repeat(200)).len(), CODE_LIMIT);
    }

    #[test]
    fn others_show_their_connection_by_color_and_the_player_its_own() {
        assert_eq!(color(Link::Direct), SUCCESS.solid());
        assert_eq!(color(Link::Relayed), SUCCESS.solid());
        assert_eq!(color(Link::Blocked), TEXT_MUTED.solid());
        assert_eq!(color(Link::Apart), TEXT_MUTED.solid());
        assert_eq!(color(Link::Offline), TEXT_MUTED.solid());
        assert_eq!(standing(Some(Link::Apart), true), Link::Apart);
        assert_eq!(standing(Some(Link::Offline), true), Link::Offline);
        assert_eq!(standing(None, true), Link::Direct);
        assert_eq!(standing(None, false), Link::Offline);
    }

    #[test]
    fn the_host_comes_first_everyone_else_follows_by_name_and_requests_last() {
        let joined = network(
            "a2",
            vec![
                player("02", "Owner", Some(Link::Direct)),
                player("01", "Xera", None),
                player("03", "bo", Some(Link::Offline)),
                player("04", "Ash", Some(Link::Direct)),
                player("05", "Bo", Some(Link::Direct)),
            ],
        );
        let names = |network: &Network| {
            let seats = seats(network).into_iter();
            seats.map(|seat| seat.name().to_owned()).collect::<Vec<_>>()
        };
        assert_eq!(names(&joined), ["Owner", "Ash", "bo", "Bo", "Xera"]);
        let applicant = |fill: &str, name: &str| Applicant {
            identity: key(fill),
            name: name.to_owned(),
        };
        let crowded = Network {
            accepted: vec![applicant("06", "Echo"), applicant("07", "Aqui")],
            applicants: vec![applicant("08", "Zed"), applicant("09", "Alibi")],
            ..joined
        };
        assert_eq!(
            names(&crowded),
            [
                "Owner", "Aqui", "Ash", "bo", "Bo", "Echo", "Xera", "Zed", "Alibi"
            ]
        );
    }

    #[cfg(feature = "qa")]
    mod staged {
        use super::*;
        use crate::model::multiplayer::bench::NETWORK_OFFSET;
        use crate::ui::testing::{click, press};
        use tempfile::TempDir;

        fn staged<'a>(
            cx: &'a mut gpui::TestAppContext,
            plan: &str,
        ) -> (
            Entity<MultiplayerPage>,
            &'a mut gpui::VisualTestContext,
            TempDir,
        ) {
            use std::cell::RefCell;

            let dir = tempfile::tempdir().unwrap();
            let paths = backend::env::Paths::new(dir.path().join("asset"), dir.path().join("data"));
            std::fs::create_dir_all(&paths.data_root).unwrap();
            let settings = "[settings]\nreduce_motion = true\ndiscord_rpc = false\n";
            std::fs::write(paths.settings_file(), settings).unwrap();
            let store = backend::settings::Settings::load(&paths).unwrap();
            cx.update(|cx| {
                crate::init(cx);
                let mut launcher = Launcher::new(paths, store, Vec::new());
                launcher.stage_multiplayer(plan);
                launcher.init(cx);
            });
            let slot: Rc<RefCell<Option<Entity<MultiplayerPage>>>> = Rc::default();
            let held = slot.clone();
            let cx = crate::ui::testing::mount(cx, move |window, cx| {
                let mut held = held.borrow_mut();
                let page =
                    held.get_or_insert_with(|| cx.new(|cx| MultiplayerPage::new(window, cx)));
                let tools = page.update(cx, |page, cx| page.tools(window, cx));
                let tools = tools.map(|tools| {
                    let corner = div().absolute().left_0().bottom_0();
                    corner.debug_selector(|| "tools".into()).child(tools)
                });
                let page = div().size_full().child(page.clone());
                page.children(tools).into_any_element()
            });
            cx.simulate_resize(gpui::size(px(600.), px(1080.)));
            cx.run_until_parked();
            let page = slot.borrow().clone().unwrap();
            (page, cx, dir)
        }

        fn restage(cx: &mut gpui::VisualTestContext, plan: &str) {
            let launcher = cx.update(|_, cx| Launcher::handle(cx));
            launcher.update(cx, |launcher, cx| {
                launcher.stage_multiplayer(plan);
                cx.notify();
            });
            cx.run_until_parked();
        }

        fn at(x: f32, y: f32) -> gpui::Point<gpui::Pixels> {
            gpui::point(px(x), px(y))
        }

        const RENEW_AT: f32 = 432.;

        const COPY_AT: f32 = 464.;

        const LOCK_AT: f32 = 496.;

        const ACT_AT: f32 = 528.;

        const SWITCH_AT: f32 = 573.;

        const FIRST: f32 = 17.;

        const CREATE_AT: f32 = 0.25;

        const JOIN_AT: f32 = 0.75;

        const SECOND: f32 = 108.;

        fn network_key(index: usize) -> Key {
            staged_key(NETWORK_OFFSET + index)
        }

        fn open(page: &Entity<MultiplayerPage>, cx: &mut gpui::VisualTestContext) -> bool {
            page.read_with(cx, |page, _| page.modal.is_open())
        }

        fn header(
            cx: &mut gpui::VisualTestContext,
            share: f32,
        ) -> Option<gpui::Point<gpui::Pixels>> {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let tools = cx.debug_bounds("tools")?;
            let x = tools.left() + tools.size.width * share;
            Some(gpui::point(x, tools.center().y))
        }

        #[gpui::test]
        fn a_fresh_install_lists_no_network_and_creates_one_at_once(cx: &mut gpui::TestAppContext) {
            let (page, cx, _dir) = staged(cx, "");
            assert!(header(cx, CREATE_AT).is_none());
            click(cx, "Create network");
            assert_eq!(sent(cx), [Request::Create]);
            assert!(!open(&page, cx));
        }

        #[gpui::test]
        fn the_plus_creates_and_the_join_icon_opens_a_dialog_that_escape_or_cancel_closes(
            cx: &mut gpui::TestAppContext,
        ) {
            let (page, cx, _dir) = staged(cx, "own=1");
            let plus = header(cx, CREATE_AT).unwrap();
            click_at(cx, plus);
            assert_eq!(sent(cx), [Request::Create]);
            assert!(!open(&page, cx));
            let join = header(cx, JOIN_AT).unwrap();
            click_at(cx, join);
            cx.simulate_input("abc");
            assert_eq!(held(&page, cx), "abc");
            press(cx, "escape");
            assert!(!open(&page, cx));
            click_at(cx, join);
            click(cx, "Cancel");
            assert!(!open(&page, cx));
            assert!(sent(cx).is_empty() && entered(cx).is_empty());
        }

        #[gpui::test]
        fn plus_and_join_rest_while_the_network_limit_is_held_or_joining(
            cx: &mut gpui::TestAppContext,
        ) {
            let networks = |joined: usize| format!("own=1,joined={joined}");
            let full = networks(NETWORKS - 1);
            let joining = format!("{},joining=1", networks(NETWORKS - 2));
            let (page, cx, _dir) = staged(cx, &full);
            for plan in [&full, &joining] {
                restage(cx, plan);
                for share in [CREATE_AT, JOIN_AT] {
                    let tool = header(cx, share).unwrap();
                    click_at(cx, tool);
                }
                assert!(sent(cx).is_empty() && !open(&page, cx), "{plan}");
            }
            restage(cx, &networks(NETWORKS - 2));
            let plus = header(cx, CREATE_AT).unwrap();
            click_at(cx, plus);
            assert_eq!(sent(cx), [Request::Create]);
            let join = header(cx, JOIN_AT).unwrap();
            click_at(cx, join);
            assert!(open(&page, cx));
        }

        #[gpui::test]
        fn each_own_network_answers_the_requests_in_its_card(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "own=2,applicants=1,elsewhere=1");
            click_at(cx, at(291., 55.));
            let first = Request::Decide(network_key(0), staged_key(201), false);
            assert_eq!(sent(cx), [first]);
            click_at(cx, at(280., 146.));
            let second = Request::Decide(network_key(1), staged_key(221), true);
            assert_eq!(sent(cx), [second]);
        }

        #[gpui::test]
        fn each_own_network_renews_its_own_code_while_online(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "own=2");
            click_at(cx, at(RENEW_AT, SECOND));
            assert_eq!(sent(cx), [Request::Renew(network_key(1))]);
            click_at(cx, at(RENEW_AT, FIRST));
            assert_eq!(sent(cx), [Request::Renew(network_key(0))]);
            restage(cx, "own=1,offline=1");
            click_at(cx, at(RENEW_AT, FIRST));
            assert!(sent(cx).is_empty());
        }

        #[gpui::test]
        fn the_code_of_an_own_network_copies_only_while_online(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "own=1,offline=1");
            click_at(cx, at(COPY_AT, FIRST));
            assert_eq!(cx.read_from_clipboard(), None);
            restage(cx, "own=1");
            click_at(cx, at(COPY_AT, FIRST));
            let copied = cx.read_from_clipboard().and_then(|item| item.text());
            assert_eq!(copied.as_deref(), Some("FSUMynaVQhGkVh"));
        }

        #[gpui::test]
        fn every_player_copies_the_code_of_a_joined_network(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "joined=1");
            click_at(cx, at(COPY_AT, FIRST));
            assert_eq!(cx.read_from_clipboard(), None);
            restage(cx, "joined=1,codes=1,offline=1");
            click_at(cx, at(COPY_AT, FIRST));
            assert_eq!(cx.read_from_clipboard(), None);
            restage(cx, "joined=1,codes=1");
            click_at(cx, at(COPY_AT, FIRST));
            let copied = cx.read_from_clipboard().and_then(|item| item.text());
            assert_eq!(copied.as_deref(), Some("3n8M2k7qWzKp5d"));
            click_at(cx, at(ACT_AT, FIRST));
            assert_eq!(sent(cx), [Request::Leave(network_key(101))]);
        }

        #[gpui::test]
        fn an_offline_page_takes_no_code(cx: &mut gpui::TestAppContext) {
            let (page, cx, _dir) = staged(cx, "own=1,offline=1");
            let join = header(cx, JOIN_AT).unwrap();
            click_at(cx, join);
            page.update(cx, |page, cx| {
                page.code.update(cx, |input, cx| input.set_text("abc", cx));
                page.enter(cx);
            });
            click(cx, "Join");
            assert!(entered(cx).is_empty());
            restage(cx, "own=1");
            click(cx, "Join");
            assert_eq!(entered(cx), ["abc"]);
        }

        #[gpui::test]
        fn a_code_is_entered_in_the_join_dialog(cx: &mut gpui::TestAppContext) {
            let (page, cx, _dir) = staged(cx, "");
            click(cx, "Join network");
            assert!(open(&page, cx));
            click(cx, "Join");
            assert!(entered(cx).is_empty());
            cx.simulate_input(" 3n8M-2k7q");
            assert_eq!(held(&page, cx), "3n8M2k7q");
            click(cx, "Join");
            assert_eq!(entered(cx), ["3n8M2k7q"]);
        }

        #[gpui::test]
        fn a_request_closes_the_dialog_and_the_join_waits_as_a_card(cx: &mut gpui::TestAppContext) {
            let (page, cx, _dir) = staged(cx, "");
            click(cx, "Join network");
            cx.simulate_input("abc");
            press(cx, "enter");
            assert_eq!(entered(cx), ["abc"]);
            assert!(open(&page, cx));
            restage(cx, "joining=1");
            assert!(!open(&page, cx));
            assert_eq!(held(&page, cx), "");
            cx.update(|window, cx| window.draw(cx).clear(cx));
            assert!(cx.debug_bounds("Join network").is_none());
            assert!(header(cx, JOIN_AT).is_some());
            click_at(cx, at(ACT_AT, FIRST));
            assert_eq!(sent(cx), [Request::Cancel]);
        }

        fn power(cx: &mut gpui::VisualTestContext) -> crate::model::multiplayer::Power {
            cx.update(|_, cx| Launcher::handle(cx).read(cx).multiplayer.power())
        }

        #[gpui::test]
        fn each_card_switches_its_own_network(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "own=1,joined=1");
            click_at(cx, at(SWITCH_AT, FIRST));
            assert_eq!(sent(cx), [Request::Switch(network_key(0), false)]);
            click_at(cx, at(SWITCH_AT, SECOND));
            assert_eq!(sent(cx), [Request::Switch(network_key(101), false)]);
        }

        #[gpui::test]
        fn a_network_created_while_multiplayer_starts_is_created_once(
            cx: &mut gpui::TestAppContext,
        ) {
            let (page, cx, _dir) = staged(cx, "power=off");
            page.update(cx, |page, cx| {
                page.create(cx);
                page.create(cx);
            });
            cx.run_until_parked();
            assert_eq!(sent(cx), [Request::Create]);
        }

        #[gpui::test]
        fn an_off_card_keeps_only_its_switch_and_its_delete(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "own=2,off=1");
            for tool in [RENEW_AT, COPY_AT, LOCK_AT] {
                click_at(cx, at(tool, SECOND));
            }
            assert!(sent(cx).is_empty());
            assert_eq!(cx.read_from_clipboard(), None);
            click_at(cx, at(ACT_AT, SECOND));
            assert_eq!(sent(cx), [Request::Delete(network_key(1))]);
            click_at(cx, at(SWITCH_AT, SECOND));
            assert_eq!(sent(cx), [Request::Switch(network_key(1), true)]);
        }

        #[gpui::test]
        fn the_players_of_an_off_network_cannot_be_removed(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "own=1,players=2,off=1");
            click_at(cx, at(291., 54.));
            assert!(sent(cx).is_empty());
        }

        #[gpui::test]
        fn with_every_network_off_the_page_lists_them_and_a_switch_starts_multiplayer(
            cx: &mut gpui::TestAppContext,
        ) {
            use crate::model::multiplayer::Power;

            let (page, cx, _dir) = staged(cx, "power=off,own=1,joined=1,off=2");
            cx.update(|window, cx| window.draw(cx).clear(cx));
            assert!(!open(&page, cx));
            assert!(header(cx, CREATE_AT).is_some());
            assert_eq!(power(cx), Power::Off);
            click_at(cx, at(SWITCH_AT, SECOND));
            cx.run_until_parked();
            assert_eq!(power(cx), Power::On);
            assert_eq!(sent(cx), [Request::Switch(network_key(101), true)]);
        }

        #[gpui::test]
        fn a_code_entered_before_multiplayer_runs_reaches_it(cx: &mut gpui::TestAppContext) {
            let code = "FSUMynaVQhGkVh";
            let (page, cx, _dir) = staged(cx, "power=off");
            page.update(cx, |page, cx| {
                page.code.update(cx, |input, cx| input.set_text(code, cx));
                page.enter(cx);
            });
            cx.run_until_parked();
            assert_eq!(entered(cx), [code]);
            assert_eq!(held(&page, cx), "");
            let launcher = cx.update(|_, cx| Launcher::handle(cx));
            let joining = launcher.read_with(cx, |launcher, _| {
                launcher.multiplayer.view().joining.clone()
            });
            assert_eq!(joining.as_deref(), Some(code));
        }

        #[gpui::test]
        fn a_waiting_join_takes_no_second_code(cx: &mut gpui::TestAppContext) {
            let (page, cx, _dir) = staged(cx, "joining=1");
            page.update(cx, |page, cx| {
                page.code.update(cx, |input, cx| input.set_text("abc", cx));
                page.enter(cx);
            });
            assert!(entered(cx).is_empty());
        }

        #[gpui::test]
        fn until_set_up_the_page_only_offers_the_setup(cx: &mut gpui::TestAppContext) {
            for plan in ["fresh=1,power=off", "power=off,own=1"] {
                let (page, cx, _dir) = staged(cx, plan);
                cx.update(|window, cx| window.draw(cx).clear(cx));
                assert!(open(&page, cx), "{plan}");
                assert!(cx.debug_bounds("Set up").is_some());
                assert!(cx.debug_bounds("Create network").is_none());
                assert!(header(cx, CREATE_AT).is_none());
            }
        }

        #[gpui::test]
        fn a_start_that_falls_back_to_off_asks_again(cx: &mut gpui::TestAppContext) {
            let (page, cx, _dir) = staged(cx, "");
            assert!(!open(&page, cx));
            restage(cx, "fresh=1,power=off");
            assert!(open(&page, cx));
        }

        fn sent(cx: &mut gpui::VisualTestContext) -> Vec<Request> {
            cx.update(|_, cx| Launcher::handle(cx).read(cx).multiplayer.sent())
        }

        fn entered(cx: &mut gpui::VisualTestContext) -> Vec<String> {
            cx.update(|_, cx| Launcher::handle(cx).read(cx).multiplayer.entered())
        }

        fn held(page: &Entity<MultiplayerPage>, cx: &mut gpui::VisualTestContext) -> String {
            page.read_with(cx, |page, cx| page.code.read(cx).text().to_owned())
        }

        fn staged_key(index: usize) -> Key {
            Key::parse(&format!("{index:064x}")).unwrap()
        }

        fn click_at(cx: &mut gpui::VisualTestContext, position: gpui::Point<gpui::Pixels>) {
            cx.simulate_click(position, gpui::Modifiers::default());
        }

        #[gpui::test]
        fn one_player_in_two_own_networks_answers_in_each_card(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "own=2,players=1,applicants=1,shared=1");
            click_at(cx, at(291., 146.));
            assert_eq!(sent(cx), [Request::Remove(network_key(1), staged_key(1))]);
            click_at(cx, at(474., 146.));
            let declined = Request::Decide(network_key(1), staged_key(201), false);
            assert_eq!(sent(cx), [declined]);
            click_at(cx, at(446., 55.));
            let accepted = Request::Decide(network_key(0), staged_key(201), true);
            assert_eq!(sent(cx), [accepted]);
        }

        #[gpui::test]
        fn a_narrow_window_keeps_the_card_tools_in_reach(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "joined=1");
            cx.simulate_resize(gpui::size(px(520.), px(1080.)));
            cx.run_until_parked();
            click_at(cx, at(446., FIRST));
            assert_eq!(sent(cx), [Request::Leave(network_key(101))]);
        }

        #[gpui::test]
        fn a_wider_window_shows_the_networks_in_two_columns(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "own=1,joined=2");
            cx.simulate_resize(gpui::size(px(1000.), px(1080.)));
            cx.run_until_parked();
            click_at(cx, at(465., FIRST));
            assert_eq!(sent(cx), [Request::Switch(network_key(0), false)]);
            click_at(cx, at(973., FIRST));
            assert_eq!(sent(cx), [Request::Switch(network_key(101), false)]);
            cx.simulate_resize(gpui::size(px(1920.), px(1080.)));
            cx.run_until_parked();
            for (x, network) in [(545., 0), (1133., 101)] {
                click_at(cx, at(x, FIRST));
                assert_eq!(sent(cx), [Request::Switch(network_key(network), false)]);
            }
        }

        #[gpui::test]
        fn the_lock_of_a_joined_network_only_shows_and_its_cross_still_leaves(
            cx: &mut gpui::TestAppContext,
        ) {
            let (_, cx, _dir) = staged(cx, "own=1,joined=1");
            let joined = network_key(101);
            for plan in ["own=1,joined=1", "own=1,joined=1,closed=1"] {
                restage(cx, plan);
                click_at(cx, at(LOCK_AT, SECOND));
                assert!(sent(cx).is_empty());
                click_at(cx, at(ACT_AT, SECOND));
                assert_eq!(sent(cx), [Request::Leave(joined)]);
            }
        }

        #[gpui::test]
        fn the_join_icon_rests_while_a_join_runs(cx: &mut gpui::TestAppContext) {
            let (page, cx, _dir) = staged(cx, "own=1,joining=1");
            let join = header(cx, JOIN_AT).unwrap();
            click_at(cx, join);
            assert!(!open(&page, cx));
            click_at(cx, at(ACT_AT, SECOND));
            assert_eq!(sent(cx), [Request::Cancel]);
            restage(cx, "own=1");
            click_at(cx, join);
            assert!(open(&page, cx));
        }

        #[gpui::test]
        fn a_network_is_locked_with_and_without_other_players(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "own=1");
            click_at(cx, at(LOCK_AT, FIRST));
            assert_eq!(sent(cx), [Request::Lock(network_key(0), true)]);
            restage(cx, "own=1,players=1");
            click_at(cx, at(LOCK_AT, FIRST));
            assert_eq!(sent(cx), [Request::Lock(network_key(0), true)]);
        }

        #[gpui::test]
        fn a_click_on_the_closed_lock_opens_it(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "own=1,players=1,joined=1,locked=1");
            click_at(cx, at(LOCK_AT, FIRST));
            assert_eq!(sent(cx), [Request::Lock(network_key(0), false)]);
        }

        #[gpui::test]
        fn deleting_a_network_with_players_asks_first_and_escape_keeps_it(
            cx: &mut gpui::TestAppContext,
        ) {
            let (page, cx, _dir) = staged(cx, "own=2,players=1");
            let delete = at(ACT_AT, FIRST);
            click_at(cx, delete);
            assert!(open(&page, cx));
            press(cx, "escape");
            assert!(!open(&page, cx) && sent(cx).is_empty());
            click_at(cx, delete);
            press(cx, "enter");
            assert!(open(&page, cx) && sent(cx).is_empty());
            click(cx, "Delete");
            assert!(!open(&page, cx));
            assert_eq!(sent(cx), [Request::Delete(network_key(0))]);
        }

        #[gpui::test]
        fn a_network_without_other_players_goes_without_asking(cx: &mut gpui::TestAppContext) {
            let (_, cx, _dir) = staged(cx, "own=2,players=1");
            click_at(cx, at(ACT_AT, SECOND));
            assert_eq!(sent(cx), [Request::Delete(network_key(1))]);
        }

        #[gpui::test]
        fn an_accepted_request_spins_until_the_player_is_in_and_takes_no_answer(
            cx: &mut gpui::TestAppContext,
        ) {
            let (_, cx, _dir) = staged(cx, "own=1,accepted=1");
            for x in [150., 200., 250., 263., 291.] {
                click_at(cx, at(x, 55.));
            }
            assert!(sent(cx).is_empty());
        }
    }
}
