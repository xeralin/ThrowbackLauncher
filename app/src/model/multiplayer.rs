use std::sync::Arc;
use std::time::Duration;

use backend::env::Paths;
use backend::log;
use backend::multiplayer::{self, Link, Network, Notify, Request, Session, Startup, Update, View};
use backend::settings::Flag;
use gpui::{AppContext, Context, EventEmitter, SharedString, Subscription};

use super::Launcher;
use super::settings::SettingsEvent;

const SETTLE_POLL: Duration = Duration::from_millis(100);

pub enum MultiplayerEvent {
    Error(SharedString),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Power {
    Off,
    On,
}

enum Pending {
    Enter(String),
    Request(Request),
}

trait Host: Send + Sync {
    fn unprompted(&self) -> bool;
    fn settled(&self) -> bool;
    fn stored(&self, name: &str) -> Vec<Network>;
    fn start(&self, name: &str, notify: Notify) -> Startup;
}

struct System(Paths);

impl Host for System {
    fn unprompted(&self) -> bool {
        multiplayer::unprompted()
    }

    fn settled(&self) -> bool {
        multiplayer::settled()
    }

    fn stored(&self, name: &str) -> Vec<Network> {
        multiplayer::stored(&self.0, name)
    }

    fn start(&self, name: &str, notify: Notify) -> Startup {
        multiplayer::start(&self.0, name, notify)
    }
}

pub struct Multiplayer {
    host: Arc<dyn Host>,
    session: Option<Arc<dyn Session>>,
    view: Option<View>,
    rest: View,
    pending: Vec<Pending>,
    power: Power,
    kept: bool,
    run: usize,
    _renames: Option<Subscription>,
}

impl EventEmitter<MultiplayerEvent> for Launcher {}

fn active(view: &View) -> bool {
    view.joining.is_some() || view.networks.iter().any(|network| network.on)
}

fn dormant(network: &mut Network) {
    for player in &mut network.players {
        player.link = player.link.map(|_| Link::Offline);
    }
    if let Some(hosted) = &mut network.hosted {
        hosted.applicants.clear();
        hosted.accepted.clear();
    }
}

fn resting(mut view: View) -> View {
    (view.online, view.joining) = (true, None);
    view.networks.iter_mut().for_each(dormant);
    view
}

impl Multiplayer {
    pub fn new(paths: &Paths) -> Self {
        Self::on(Arc::new(System(paths.clone())))
    }

    fn on(host: Arc<dyn Host>) -> Self {
        Self {
            host,
            session: None,
            view: None,
            rest: View {
                online: true,
                joining: None,
                networks: Vec::new(),
            },
            pending: Vec::new(),
            power: Power::Off,
            kept: false,
            run: 0,
            _renames: None,
        }
    }

    pub fn view(&self) -> &View {
        self.view.as_ref().unwrap_or(&self.rest)
    }

    #[cfg(test)]
    pub fn power(&self) -> Power {
        self.power
    }

    pub fn shutdown(&mut self) {
        self.session = None;
    }

    pub fn creating(&self) -> bool {
        let create = |held: &Pending| matches!(held, Pending::Request(Request::Create));
        self.pending.iter().any(create)
    }

    fn waiting(&self) -> bool {
        self.power == Power::Off && self.rest.networks.iter().any(|network| network.on)
    }

    fn hold(&mut self, request: Request) {
        let networks = &mut self.rest.networks;
        match &request {
            Request::Cancel => {
                self.pending
                    .retain(|held| !matches!(held, Pending::Enter(_)));
                self.rest.joining = None;
                return;
            }
            Request::Switch(key, on) => {
                let held = networks.iter_mut().filter(|network| network.key == *key);
                held.for_each(|network| network.on = *on);
            }
            Request::Leave(key) | Request::Delete(key) => {
                networks.retain(|network| network.key != *key);
            }
            _ => {}
        }
        self.pending.push(Pending::Request(request));
    }

    fn rename(&mut self, name: &str) {
        if let Some(session) = &self.session {
            return session.request(Request::Rename(name.to_owned()));
        }
        let own = multiplayer::shown(name);
        let players = self
            .rest
            .networks
            .iter_mut()
            .flat_map(|network| &mut network.players);
        for player in players.filter(|player| player.link.is_none()) {
            player.name.clone_from(&own);
        }
    }

    fn start(&mut self, cx: &mut Context<Launcher>) {
        if self.power != Power::Off {
            return;
        }
        self.power = Power::On;
        let (run, host) = (self.run, self.host.clone());
        cx.spawn(async move |this, cx| {
            while !host.settled() {
                cx.background_executor().timer(SETTLE_POLL).await;
                let current = this.update(cx, |this, _| this.multiplayer.run == run);
                if !current.unwrap_or(false) {
                    return;
                }
            }
            let named = this.update(cx, |this, _| {
                (this.multiplayer.run == run).then(|| this.settings.username().to_string())
            });
            let Ok(Some(name)) = named else {
                return;
            };
            let (updates, inbox) = async_channel::unbounded();
            let notify: Notify = Arc::new(move |update| {
                updates.try_send(update).ok();
            });
            let startup = host.start(&name, notify);
            let started = cx.background_spawn(async move { startup() }).await;
            let begun = this.update(cx, |this, cx| this.begin(run, &name, started, cx));
            if !begun.unwrap_or(false) {
                return;
            }
            while let Ok(update) = inbox.recv().await {
                let mut updates = vec![update];
                updates.extend(std::iter::from_fn(|| inbox.try_recv().ok()));
                let view = |update: &Update| matches!(update, Update::View(_));
                let newest = updates.iter().rposition(view);
                let applied = this.update(cx, |this, cx| {
                    for (index, update) in updates.into_iter().enumerate() {
                        let stale = view(&update) && Some(index) != newest;
                        if stale || this.multiplayer.run != run {
                            continue;
                        }
                        let failed = matches!(update, Update::Unattached(_));
                        this.multiplayer.apply(update, cx);
                        if failed {
                            this.settings.set_flag(Flag::MultiplayerEnabled, false, cx);
                        }
                    }
                    this.multiplayer.run == run
                });
                if !applied.unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Launcher>) {
        if let Some(view) = self.view.take() {
            self.rest = resting(view);
        }
        self.session = None;
        self.power = Power::Off;
        self.kept = false;
        self.run += 1;
        cx.notify();
    }

    fn fail(&mut self, message: String, cx: &mut Context<Launcher>) {
        self.stop(cx);
        cx.emit(MultiplayerEvent::Error(message.into()));
    }

    fn apply(&mut self, update: Update, cx: &mut Context<Launcher>) {
        match update {
            Update::View(view) => {
                let known = self.view.as_ref();
                if let (Some(session), None) = (&self.session, known) {
                    session.clone().attach();
                }
                let falling = known.is_some_and(active) && !active(&view);
                self.view = Some(view);
                if falling {
                    return self.stop(cx);
                }
            }
            Update::Failed(message) => return cx.emit(MultiplayerEvent::Error(message.into())),
            Update::Unattached(message) => return self.fail(message, cx),
            Update::Detached(detail) => {
                let message = log::fail("Multiplayer stopped unexpectedly", detail);
                return self.fail(message, cx);
            }
        }
        cx.notify();
    }
}

#[cfg(feature = "qa")]
pub(crate) mod bench {
    use std::cell::RefCell;

    use backend::multiplayer::{Applicant, Hosted, Key, Link, Network, Player};

    use super::*;

    const CODE: &str = "FSUMynaVQhGkVh";
    const JOINED: &str = "3n8M2k7qWzKp5d";
    pub(crate) const NETWORK_OFFSET: usize = 1000;

    thread_local! {
        static SENT: RefCell<Vec<Request>> = const { RefCell::new(Vec::new()) };
        static ENTERED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    struct Staged;

    impl Session for Staged {
        fn enter(&self, code: &str) -> Result<(), String> {
            ENTERED.with_borrow_mut(|entered| entered.push(code.to_owned()));
            Ok(())
        }

        fn request(&self, request: Request) {
            SENT.with_borrow_mut(|sent| sent.push(request));
        }

        fn attach(self: Arc<Self>) {}
    }

    struct Unplugged(Arc<dyn Host>);

    struct Bare(Arc<dyn Session>);

    struct Bench(Vec<Network>);

    impl Host for Bench {
        fn unprompted(&self) -> bool {
            false
        }

        fn settled(&self) -> bool {
            true
        }

        fn stored(&self, _: &str) -> Vec<Network> {
            self.0.clone()
        }

        fn start(&self, _: &str, _: Notify) -> Startup {
            Box::new(|| Ok(Arc::new(Staged) as Arc<dyn Session>))
        }
    }

    impl Host for Unplugged {
        fn unprompted(&self) -> bool {
            false
        }

        fn settled(&self) -> bool {
            self.0.settled()
        }

        fn stored(&self, name: &str) -> Vec<Network> {
            self.0.stored(name)
        }

        fn start(&self, name: &str, notify: Notify) -> Startup {
            let startup = self.0.start(name, notify);
            Box::new(move || Ok(Arc::new(Bare(startup()?)) as Arc<dyn Session>))
        }
    }

    impl Session for Bare {
        fn enter(&self, code: &str) -> Result<(), String> {
            self.0.enter(code)
        }

        fn request(&self, request: Request) {
            self.0.request(request);
        }

        fn attach(self: Arc<Self>) {}
    }

    impl Launcher {
        pub fn stage_multiplayer(&mut self, plan: &str) {
            if plan != "live" {
                let fresh = plan.split(',').any(|part| part == "fresh=1");
                self.settings
                    .store
                    .set_flag(Flag::MultiplayerEnabled, !fresh);
            }
            self.multiplayer.stage(plan);
        }
    }

    impl Multiplayer {
        #[cfg(test)]
        pub fn sent(&self) -> Vec<Request> {
            SENT.with_borrow_mut(std::mem::take)
        }

        #[cfg(test)]
        pub fn entered(&self) -> Vec<String> {
            ENTERED.with_borrow_mut(std::mem::take)
        }

        fn stage(&mut self, plan: &str) {
            if plan == "live" {
                self.host = Arc::new(Unplugged(self.host.clone()));
                return;
            }
            let key = |index: usize| Key::parse(&format!("{index:064x}")).expect("hex");
            let player = |index: usize, name: String, link: Link| Player {
                identity: key(index),
                name,
                link: (index != 0).then_some(link),
            };
            let network = |index: usize, host: Player| Network {
                key: key(NETWORK_OFFSET + index),
                players: vec![host],
                locked: false,
                on: true,
                hosted: None,
            };
            let own = |index: usize| {
                let mut own = network(index, player(0, "Xera".to_owned(), Link::Direct));
                own.hosted = Some(Hosted {
                    code: CODE.to_owned(),
                    applicants: Vec::new(),
                    accepted: Vec::new(),
                });
                own
            };
            let mut view = View {
                online: true,
                joining: None,
                networks: Vec::new(),
            };
            let links = [
                Link::Direct,
                Link::Offline,
                Link::Relayed,
                Link::Blocked,
                Link::Apart,
            ];
            self.power = Power::On;
            let mut off = 0;
            for (name, value) in plan.split(',').filter_map(|part| part.split_once('=')) {
                let count = value.parse().unwrap_or(0);
                let first = view.networks.first_mut();
                let first = first.filter(|network| network.hosted.is_some());
                match name {
                    "power" if value == "off" => self.power = Power::Off,
                    "offline" if value == "1" => view.online = false,
                    "off" => off = count,
                    "joining" => view.joining = (value == "1").then(|| JOINED.to_owned()),
                    "own" => {
                        view.networks.splice(0..0, (0..count).map(own));
                    }
                    "locked" => {
                        if let Some(first) = first {
                            first.locked = value == "1";
                        }
                    }
                    "closed" => {
                        let joined = view
                            .networks
                            .iter_mut()
                            .filter(|network| network.hosted.is_none());
                        for network in joined {
                            network.locked = value == "1";
                        }
                    }
                    "applicants" => {
                        if let Some(hosted) = first.and_then(|first| first.hosted.as_mut()) {
                            hosted.applicants.extend((1..=count).map(|index| Applicant {
                                identity: key(200 + index),
                                name: format!("Guest {index}"),
                            }));
                        }
                    }
                    "elsewhere" => {
                        let hosted = view.networks.iter_mut();
                        let second = hosted.filter_map(|network| network.hosted.as_mut()).nth(1);
                        if let Some(hosted) = second {
                            hosted.applicants.extend((1..=count).map(|index| Applicant {
                                identity: key(220 + index),
                                name: format!("Visitor {index}"),
                            }));
                        }
                    }
                    "shared" if value == "1" => {
                        let mut hosted = view.networks.iter_mut();
                        let mut hosted = hosted.by_ref().filter(|network| network.hosted.is_some());
                        if let (Some(first), Some(second)) = (hosted.next(), hosted.next()) {
                            second.players.extend(first.players.iter().skip(1).cloned());
                            if let (Some(from), Some(to)) = (&first.hosted, &mut second.hosted) {
                                to.applicants.extend(from.applicants.iter().cloned());
                            }
                        }
                    }
                    "accepted" => {
                        if let Some(hosted) = first.and_then(|first| first.hosted.as_mut()) {
                            hosted.accepted.extend((1..=count).map(|index| Applicant {
                                identity: key(250 + index),
                                name: format!("Joiner {index}"),
                            }));
                        }
                    }
                    "players" => {
                        if let Some(first) = first {
                            first.players.extend((1..=count).map(|index| {
                                player(
                                    index,
                                    format!("Player {index}"),
                                    links[(index - 1) % links.len()],
                                )
                            }));
                        }
                    }
                    "joined" => view.networks.extend((1..=count).map(|index| {
                        let host = player(100 + index, format!("Owner {index}"), Link::Direct);
                        let mut joined = network(100 + index, host);
                        joined
                            .players
                            .push(player(0, "Xera".to_owned(), Link::Direct));
                        joined
                    })),
                    _ => {}
                }
            }
            let first_off = view.networks.len().saturating_sub(off);
            for network in &mut view.networks[first_off..] {
                network.on = false;
                dormant(network);
            }
            let on = self.power != Power::Off;
            self.session = on.then(|| Arc::new(Staged) as Arc<dyn Session>);
            self.rest = resting(view.clone());
            self.host = Arc::new(Bench(self.rest.networks.clone()));
            self.view = on.then_some(view);
        }
    }
}

impl Launcher {
    fn begin(
        &mut self,
        run: usize,
        name: &str,
        started: Result<Arc<dyn Session>, String>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.multiplayer.run != run {
            return false;
        }
        match started {
            Ok(session) => {
                let current = self.settings.username();
                if current != name {
                    session.request(Request::Rename(current.to_string()));
                }
                let multiplayer = &mut self.multiplayer;
                let on = multiplayer.rest.networks.iter().any(|network| network.on);
                let mut rising = multiplayer.kept || on;
                for pending in std::mem::take(&mut multiplayer.pending) {
                    match pending {
                        Pending::Enter(code) => match session.enter(&code) {
                            Ok(()) => rising = true,
                            Err(message) => {
                                multiplayer.rest.joining = None;
                                cx.emit(MultiplayerEvent::Error(message.into()));
                            }
                        },
                        Pending::Request(request) => {
                            rising |= matches!(request, Request::Create);
                            session.request(request);
                        }
                    }
                }
                multiplayer.session = Some(session);
                if !rising {
                    multiplayer.stop(cx);
                }
                cx.notify();
                rising
            }
            Err(message) => {
                (self.multiplayer.power, self.multiplayer.kept) = (Power::Off, false);
                self.settings.set_flag(Flag::MultiplayerEnabled, false, cx);
                cx.emit(MultiplayerEvent::Error(message.into()));
                cx.notify();
                false
            }
        }
    }

    fn follow_names(&mut self, cx: &mut Context<Self>) {
        let renames = cx.subscribe(&cx.entity(), |launcher, _, event, cx| {
            if matches!(event, SettingsEvent::UsernameSaved) {
                let name = launcher.settings.username().to_string();
                launcher.multiplayer.rename(&name);
                cx.notify();
            }
        });
        self.multiplayer._renames = Some(renames);
    }

    pub fn multiplayer_asks(&self) -> bool {
        !self.settings.flag(Flag::MultiplayerEnabled) || self.multiplayer.waiting()
    }

    pub fn turn_on_multiplayer(&mut self, cx: &mut Context<Self>) {
        self.settings.set_flag(Flag::MultiplayerEnabled, true, cx);
        if self.multiplayer.power == Power::Off {
            self.multiplayer.kept = true;
            self.multiplayer.start(cx);
        }
    }

    pub fn send_multiplayer(&mut self, request: Request, cx: &mut Context<Self>) {
        if let Some(session) = &self.multiplayer.session {
            return session.request(request);
        }
        self.multiplayer.hold(request);
        if !self.multiplayer.pending.is_empty() {
            self.multiplayer.start(cx);
        }
        cx.notify();
    }

    pub fn enter_code(&mut self, code: &str, cx: &mut Context<Self>) {
        let multiplayer = &mut self.multiplayer;
        let entered = match &multiplayer.session {
            Some(session) => session.enter(code),
            None => multiplayer::readable(code),
        };
        if let Err(message) = entered {
            return cx.emit(MultiplayerEvent::Error(message.into()));
        }
        if multiplayer.session.is_none() {
            multiplayer.pending.push(Pending::Enter(code.to_owned()));
            multiplayer.rest.joining = Some(code.to_owned());
            multiplayer.start(cx);
        }
    }

    pub fn resume_multiplayer(&mut self, cx: &mut Context<Self>) {
        self.follow_names(cx);
        let host = self.multiplayer.host.clone();
        let name = self.settings.username().to_string();
        let (set_up, run) = (
            self.settings.flag(Flag::MultiplayerEnabled),
            self.multiplayer.run,
        );
        let found = cx.background_spawn(async move {
            let stored = host.stored(&name);
            let wanted = set_up && stored.iter().any(|network| network.on);
            let unprompted = wanted && host.unprompted();
            (stored, unprompted)
        });
        cx.spawn(async move |this, cx| {
            let (stored, unprompted) = found.await;
            this.update(cx, |this, cx| {
                let multiplayer = &mut this.multiplayer;
                if multiplayer.run != run || multiplayer.power != Power::Off {
                    return;
                }
                multiplayer.rest.networks = stored;
                if unprompted && this.settings.flag(Flag::MultiplayerEnabled) {
                    this.multiplayer.start(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::fs;
    use std::rc::Rc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use backend::multiplayer::{Applicant, Hosted, Key, Player};
    use backend::settings::Settings as Store;
    use gpui::{AppContext, Entity, TestAppContext};

    use super::*;

    const OWN: &str = "Fn63E56Rnxa75D";

    #[derive(Default)]
    struct Script {
        unprompted: bool,
        echo: bool,
        lingering: AtomicBool,
        failure: Option<&'static str>,
        stored: Vec<Network>,
        calls: Mutex<Vec<String>>,
        notify: Mutex<Vec<Notify>>,
    }

    #[derive(Clone)]
    struct Fake(Arc<Script>);

    impl Fake {
        fn call(&self, name: impl Into<String>) {
            self.0.calls.lock().unwrap().push(name.into());
        }
    }

    impl Host for Fake {
        fn unprompted(&self) -> bool {
            self.0.unprompted
        }

        fn settled(&self) -> bool {
            !self.0.lingering.load(Ordering::Relaxed)
        }

        fn stored(&self, _: &str) -> Vec<Network> {
            self.0.stored.clone()
        }

        fn start(&self, name: &str, notify: Notify) -> Startup {
            self.call(format!("start {name}"));
            let fake = self.clone();
            Box::new(move || {
                if let Some(message) = fake.0.failure {
                    return Err(message.to_owned());
                }
                if fake.0.echo {
                    notify(listing(Vec::new(), false));
                }
                fake.0.notify.lock().unwrap().push(notify);
                Ok(Arc::new(fake) as Arc<dyn Session>)
            })
        }
    }

    impl Session for Fake {
        fn enter(&self, code: &str) -> Result<(), String> {
            self.call(format!("enter {code}"));
            let notify = self.0.notify.lock().unwrap().last().cloned();
            if let Some(notify) = notify.filter(|_| self.0.echo) {
                notify(listing(Vec::new(), true));
            }
            match code {
                "BAD" => Err("Code is not valid".to_owned()),
                OWN => Err("Code is your own".to_owned()),
                _ => Ok(()),
            }
        }

        fn request(&self, request: Request) {
            self.call(format!("{request:?}"));
        }

        fn attach(self: Arc<Self>) {
            self.call("attach".to_owned());
        }
    }

    struct Stage {
        launcher: Entity<Launcher>,
        script: Arc<Script>,
        events: Rc<RefCell<Vec<String>>>,
        notified: Rc<Cell<usize>>,
        _dir: tempfile::TempDir,
    }

    impl Stage {
        fn new(cx: &mut TestAppContext, script: Script) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::new(dir.path().join("asset"), dir.path().join("data"));
            fs::create_dir_all(&paths.data_root).unwrap();
            fs::write(paths.settings_file(), "[settings]\nusername = 'Xera'\n").unwrap();
            let store = Store::load(&paths).unwrap();
            let script = Arc::new(script);
            let launcher = cx.new(|_| {
                let mut launcher = Launcher::new(paths, store, Vec::new());
                launcher.multiplayer = Multiplayer::on(Arc::new(Fake(script.clone())));
                launcher
            });
            let events = Rc::new(RefCell::new(Vec::new()));
            let notified = Rc::new(Cell::new(0));
            cx.update(|cx| {
                let seen = events.clone();
                cx.subscribe(&launcher, move |_, event: &MultiplayerEvent, _| {
                    let MultiplayerEvent::Error(text) = event;
                    seen.borrow_mut().push(text.to_string());
                })
                .detach();
                let count = notified.clone();
                cx.observe(&launcher, move |_, _| count.set(count.get() + 1))
                    .detach();
            });
            Self {
                launcher,
                script,
                events,
                notified,
                _dir: dir,
            }
        }

        fn linger(&self, lingering: bool) {
            self.script.lingering.store(lingering, Ordering::Relaxed);
        }

        fn wait(&self, cx: &mut TestAppContext, polls: u32) {
            cx.executor().advance_clock(SETTLE_POLL * polls);
            cx.run_until_parked();
        }

        fn set_up(&self, cx: &mut TestAppContext) {
            self.launcher.update(cx, |launcher, cx| {
                launcher
                    .settings
                    .set_flag(Flag::MultiplayerEnabled, true, cx)
            });
        }

        fn turn_on(&self, cx: &mut TestAppContext) {
            self.launcher
                .update(cx, |launcher, cx| launcher.turn_on_multiplayer(cx));
            cx.run_until_parked();
        }

        fn stop(&self, cx: &mut TestAppContext) {
            self.launcher
                .update(cx, |launcher, cx| launcher.multiplayer.stop(cx));
        }

        fn up(&self, cx: &mut TestAppContext) {
            self.turn_on(cx);
            self.send(cx, view("CODE"));
            self.calls();
            self.notified();
        }

        fn send(&self, cx: &mut TestAppContext, update: Update) {
            let notify = self.script.notify.lock().unwrap().last().unwrap().clone();
            notify(update);
            cx.run_until_parked();
        }

        fn shown(&self, cx: &mut TestAppContext) -> (Option<String>, Power) {
            self.launcher.read_with(cx, |launcher, _| {
                let multiplayer = &launcher.multiplayer;
                let networks = &multiplayer.view().networks;
                let hosted = networks.first().and_then(|network| network.hosted.as_ref());
                let code = hosted.map(|hosted| hosted.code.clone());
                (code, multiplayer.power())
            })
        }

        fn switches(&self, cx: &mut TestAppContext) -> Vec<bool> {
            self.launcher.read_with(cx, |launcher, _| {
                let networks = &launcher.multiplayer.view().networks;
                networks.iter().map(|network| network.on).collect()
            })
        }

        fn wanted(&self, cx: &mut TestAppContext) -> bool {
            self.launcher.read_with(cx, |launcher, _| {
                launcher.settings.flag(Flag::MultiplayerEnabled)
            })
        }

        fn asks(&self, cx: &mut TestAppContext) -> bool {
            self.launcher
                .read_with(cx, |launcher, _| launcher.multiplayer_asks())
        }

        fn request(&self, cx: &mut TestAppContext, request: Request) {
            self.launcher
                .update(cx, |launcher, cx| launcher.send_multiplayer(request, cx));
            cx.run_until_parked();
        }

        fn enter(&self, cx: &mut TestAppContext, code: &str) {
            self.launcher
                .update(cx, |launcher, cx| launcher.enter_code(code, cx));
            cx.run_until_parked();
        }

        fn resume(&self, cx: &mut TestAppContext) -> Vec<String> {
            self.launcher
                .update(cx, |launcher, cx| launcher.resume_multiplayer(cx));
            cx.run_until_parked();
            self.calls()
        }

        fn calls(&self) -> Vec<String> {
            std::mem::take(&mut self.script.calls.lock().unwrap())
        }

        fn events(&self) -> Vec<String> {
            self.events.take()
        }

        fn notified(&self) -> usize {
            self.notified.take()
        }
    }

    fn key(fill: &str) -> Key {
        Key::parse(&fill.repeat(32)).unwrap()
    }

    fn network(fill: &str, on: bool) -> Network {
        Network {
            key: key(fill),
            locked: false,
            on,
            players: vec![Player {
                identity: key("01"),
                name: "Xera".to_owned(),
                link: None,
            }],
            hosted: Some(Hosted {
                code: "CODE".to_owned(),
                applicants: Vec::new(),
                accepted: Vec::new(),
            }),
        }
    }

    fn listing(networks: Vec<Network>, joining: bool) -> Update {
        Update::View(View {
            online: true,
            joining: joining.then(|| "CODE".to_owned()),
            networks,
        })
    }

    fn view(code: &str) -> Update {
        asking(code, &[])
    }

    fn asking(code: &str, names: &[&str]) -> Update {
        let applicant = |(index, name): (usize, &&str)| Applicant {
            identity: key(&format!("{:02}", index + 10)),
            name: name.to_string(),
        };
        let mut own = network("a1", true);
        own.hosted = Some(Hosted {
            code: code.to_owned(),
            applicants: names.iter().enumerate().map(applicant).collect(),
            accepted: Vec::new(),
        });
        listing(vec![own], false)
    }

    fn quiet() -> Update {
        listing(vec![network("a1", false)], false)
    }

    fn switch(fill: &str, on: bool) -> String {
        format!("{:?}", Request::Switch(key(fill), on))
    }

    #[gpui::test]
    fn turning_on_starts_the_network_and_then_the_adapter(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        assert_eq!(stage.shown(cx), (None, Power::Off));
        assert!(stage.asks(cx));
        stage.turn_on(cx);
        stage.turn_on(cx);
        assert_eq!(stage.calls(), ["start Xera"]);
        assert_eq!(stage.shown(cx), (None, Power::On));
        assert!(!stage.asks(cx));
        stage.send(cx, view("CODE"));
        assert_eq!(stage.calls(), ["attach"]);
        assert_eq!(stage.shown(cx), (Some("CODE".to_owned()), Power::On));
        stage.send(cx, view("OTHER"));
        assert!(stage.calls().is_empty());
        assert_eq!(stage.shown(cx), (Some("OTHER".to_owned()), Power::On));
        assert!(stage.events().is_empty());
        assert!(stage.wanted(cx));
    }

    #[gpui::test]
    fn turning_on_by_hand_keeps_running_without_a_network(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        stage.turn_on(cx);
        stage.send(cx, listing(Vec::new(), false));
        stage.send(cx, listing(Vec::new(), false));
        assert_eq!(stage.shown(cx), (None, Power::On));
        assert_eq!(stage.calls(), ["start Xera", "attach"]);
    }

    #[gpui::test]
    fn a_failed_adapter_setup_switches_off_for_good(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        stage.turn_on(cx);
        stage.send(cx, view("CODE"));
        let failed = Update::Unattached("Multiplayer setup failed".to_owned());
        stage.send(cx, failed);
        assert_eq!(stage.events(), ["Multiplayer setup failed"]);
        assert_eq!(stage.shown(cx), (Some("CODE".to_owned()), Power::Off));
        assert!(!stage.wanted(cx) && stage.asks(cx));
        stage.calls();
        stage.turn_on(cx);
        assert_eq!(stage.calls(), ["start Xera"]);
    }

    #[gpui::test]
    fn switching_the_last_network_off_ends_the_session_and_ignores_its_late_news(
        cx: &mut TestAppContext,
    ) {
        let stage = Stage::new(cx, Script::default());
        stage.up(cx);
        let first = stage.script.notify.lock().unwrap().last().unwrap().clone();
        stage.request(cx, Request::Switch(key("a1"), false));
        assert_eq!(stage.calls(), [switch("a1", false)]);
        stage.send(cx, quiet());
        assert_eq!(stage.shown(cx), (Some("CODE".to_owned()), Power::Off));
        assert_eq!(stage.switches(cx), [false]);
        assert!(stage.wanted(cx) && !stage.asks(cx));
        first(Update::Unattached("Multiplayer setup failed".to_owned()));
        first(view("LATE"));
        cx.run_until_parked();
        assert_eq!(stage.shown(cx), (Some("CODE".to_owned()), Power::Off));
        assert!(stage.events().is_empty());
        stage.request(cx, Request::Switch(key("a1"), true));
        assert_eq!(stage.switches(cx), [true]);
        assert_eq!(stage.shown(cx).1, Power::On);
        assert_eq!(stage.calls(), ["start Xera".to_owned(), switch("a1", true)]);
    }

    #[gpui::test]
    fn a_restart_waits_until_the_last_session_is_gone(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        stage.up(cx);
        stage.send(cx, quiet());
        stage.linger(true);
        stage.request(cx, Request::Switch(key("a1"), true));
        stage.request(cx, Request::Lock(key("a1"), true));
        stage.wait(cx, 3);
        assert!(stage.calls().is_empty());
        assert_eq!(stage.shown(cx), (Some("CODE".to_owned()), Power::On));
        stage.linger(false);
        stage.wait(cx, 1);
        let locked = format!("{:?}", Request::Lock(key("a1"), true));
        assert_eq!(
            stage.calls(),
            ["start Xera".to_owned(), switch("a1", true), locked]
        );
        stage.wait(cx, 3);
        assert!(stage.calls().is_empty());
        stage.send(cx, view("LIVE"));
        assert_eq!(stage.shown(cx), (Some("LIVE".to_owned()), Power::On));
        assert_eq!(stage.calls(), ["attach"]);

        stage.send(cx, quiet());
        stage.linger(true);
        stage.request(cx, Request::Switch(key("a1"), true));
        stage.request(cx, Request::Switch(key("a1"), false));
        stage.linger(false);
        stage.wait(cx, 3);
        assert_eq!(
            stage.calls(),
            [
                "start Xera".to_owned(),
                switch("a1", true),
                switch("a1", false)
            ]
        );
        assert_eq!(stage.shown(cx), (Some("CODE".to_owned()), Power::Off));
        assert!(stage.wanted(cx));
        assert!(stage.events().is_empty());
    }

    #[gpui::test]
    fn a_start_by_hand_before_the_launch_check_ends_starts_once(cx: &mut TestAppContext) {
        let script = Script {
            unprompted: true,
            stored: vec![network("a1", true)],
            ..Script::default()
        };
        let stage = Stage::new(cx, script);
        stage.set_up(cx);
        stage.launcher.update(cx, |launcher, cx| {
            launcher.resume_multiplayer(cx);
            launcher.turn_on_multiplayer(cx);
        });
        cx.run_until_parked();
        assert_eq!(stage.calls(), ["start Xera"]);
        assert_eq!(stage.shown(cx), (None, Power::On));
    }

    #[gpui::test]
    fn a_session_that_comes_up_after_stopping_is_dropped(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        let session: Arc<dyn Session> = Arc::new(Fake(stage.script.clone()));
        let begun = stage.launcher.update(cx, |launcher, cx| {
            let run = launcher.multiplayer.run;
            launcher.multiplayer.stop(cx);
            launcher.begin(run, "Xera", Ok(session), cx)
        });
        assert!(!begun);
        assert!(stage.calls().is_empty());
        assert_eq!(stage.shown(cx), (None, Power::Off));
    }

    #[gpui::test]
    fn a_name_saved_while_the_session_started_reaches_it(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        let session: Arc<dyn Session> = Arc::new(Fake(stage.script.clone()));
        let begun = stage.launcher.update(cx, |launcher, cx| {
            launcher.multiplayer.kept = true;
            let run = launcher.multiplayer.run;
            launcher.begin(run, "Old", Ok(session), cx)
        });
        assert!(begun);
        assert_eq!(stage.calls(), [r#"Rename("Xera")"#]);
        stage.stop(cx);
        stage.turn_on(cx);
        assert_eq!(stage.calls(), ["start Xera"]);
    }

    #[gpui::test]
    fn a_waiting_start_that_fails_turns_the_wish_off(cx: &mut TestAppContext) {
        let script = Script {
            lingering: AtomicBool::new(true),
            failure: Some("Multiplayer start failed"),
            ..Script::default()
        };
        let stage = Stage::new(cx, script);
        stage.turn_on(cx);
        assert!(stage.wanted(cx));
        assert_eq!(stage.shown(cx), (None, Power::On));
        stage.linger(false);
        stage.wait(cx, 1);
        assert_eq!(stage.calls(), ["start Xera"]);
        assert_eq!(stage.events(), ["Multiplayer start failed"]);
        assert_eq!(stage.shown(cx), (None, Power::Off));
        assert!(!stage.wanted(cx));
    }

    #[gpui::test]
    fn codes_and_requests_reach_the_session_and_failures_arrive(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        stage.up(cx);
        stage.enter(cx, "CODE");
        stage.enter(cx, "BAD");
        assert_eq!(stage.events(), ["Code is not valid"]);
        stage.request(cx, Request::Remove(key("a1"), key("02")));
        let removed = format!("Remove({:?}, {:?})", key("a1"), key("02"));
        assert_eq!(
            stage.calls(),
            ["enter CODE".to_owned(), "enter BAD".to_owned(), removed]
        );
        stage.send(cx, Update::Failed("Network is full".to_owned()));
        assert_eq!(stage.events(), ["Network is full"]);
        assert_eq!(stage.notified(), 0);
        assert_eq!(stage.shown(cx).1, Power::On);
    }

    #[gpui::test]
    fn a_join_while_nothing_runs_starts_and_its_end_stops_again(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        stage.set_up(cx);
        stage.enter(cx, "BAD");
        assert_eq!(stage.events(), ["Code is not valid"]);
        assert!(stage.calls().is_empty());
        stage.enter(cx, "FSUMynaVQhGkVh");
        assert_eq!(stage.calls(), ["start Xera", "enter FSUMynaVQhGkVh"]);
        let joining = |cx: &mut TestAppContext| {
            stage.launcher.read_with(cx, |launcher, _| {
                launcher.multiplayer.view().joining.is_some()
            })
        };
        assert!(joining(cx));
        stage.send(cx, listing(Vec::new(), true));
        assert_eq!(stage.shown(cx), (None, Power::On));
        stage.send(cx, Update::Failed("Join request declined".to_owned()));
        stage.send(cx, listing(Vec::new(), false));
        assert_eq!(stage.shown(cx), (None, Power::Off));
        assert!(!joining(cx));
        assert_eq!(stage.events(), ["Join request declined"]);
    }

    #[gpui::test]
    fn a_held_code_the_session_turns_away_leaves_no_join_behind(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        stage.set_up(cx);
        stage.enter(cx, OWN);
        assert_eq!(
            stage.calls(),
            ["start Xera".to_owned(), format!("enter {OWN}")]
        );
        assert_eq!(stage.events(), ["Code is your own"]);
        let joining = stage.launcher.read_with(cx, |launcher, _| {
            launcher.multiplayer.view().joining.clone()
        });
        assert_eq!((joining, stage.shown(cx).1), (None, Power::Off));
    }

    #[gpui::test]
    fn a_join_started_while_nothing_runs_never_looks_ended_before_it_ends(cx: &mut TestAppContext) {
        let script = Script {
            echo: true,
            ..Script::default()
        };
        let stage = Stage::new(cx, script);
        stage.set_up(cx);
        let seen = Rc::new(RefCell::new(Vec::new()));
        cx.update(|cx| {
            let seen = seen.clone();
            cx.observe(&stage.launcher, move |launcher, cx| {
                let joining = launcher.read(cx).multiplayer.view().joining.is_some();
                seen.borrow_mut().push(joining);
            })
            .detach();
        });
        stage.enter(cx, "FSUMynaVQhGkVh");
        assert!(stage.calls().contains(&"attach".to_owned()));
        assert!(!seen.borrow().is_empty() && seen.borrow().iter().all(|joining| *joining));
    }

    #[gpui::test]
    fn actions_held_during_a_start_count_only_by_where_they_end(cx: &mut TestAppContext) {
        let script = Script {
            stored: vec![network("a1", false), network("a2", false)],
            ..Script::default()
        };
        let stage = Stage::new(cx, script);
        stage.set_up(cx);
        stage.resume(cx);
        stage.linger(true);
        for (fill, on) in [("a1", true), ("a1", false), ("a2", true)] {
            stage.request(cx, Request::Switch(key(fill), on));
        }
        stage.linger(false);
        stage.wait(cx, 1);
        let notify = stage.script.notify.lock().unwrap().last().unwrap().clone();
        for [first, second] in [[true, false], [false, false], [false, true]] {
            notify(listing(
                vec![network("a1", first), network("a2", second)],
                false,
            ));
        }
        cx.run_until_parked();
        assert_eq!(stage.shown(cx).1, Power::On);
        assert_eq!(stage.switches(cx), [false, true]);
    }

    #[gpui::test]
    fn a_cancel_before_the_start_ends_drops_the_code_and_the_start(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        stage.linger(true);
        stage.enter(cx, "FSUMynaVQhGkVh");
        stage.request(cx, Request::Cancel);
        stage.linger(false);
        stage.wait(cx, 1);
        assert_eq!(stage.calls(), ["start Xera"]);
        assert_eq!(stage.shown(cx), (None, Power::Off));
        let joining = stage.launcher.read_with(cx, |launcher, _| {
            launcher.multiplayer.view().joining.is_some()
        });
        assert!(!joining);
    }

    #[gpui::test]
    fn leaving_or_deleting_while_nothing_runs_starts_only_for_the_change(cx: &mut TestAppContext) {
        let script = Script {
            unprompted: true,
            stored: vec![network("a1", false), network("a2", false)],
            ..Script::default()
        };
        let stage = Stage::new(cx, script);
        stage.set_up(cx);
        assert!(stage.resume(cx).is_empty());
        assert_eq!(stage.switches(cx), [false, false]);
        stage.request(cx, Request::Delete(key("a2")));
        let deleted = format!("{:?}", Request::Delete(key("a2")));
        assert_eq!(stage.calls(), ["start Xera".to_owned(), deleted]);
        assert_eq!(stage.shown(cx), (Some("CODE".to_owned()), Power::Off));
        stage.request(cx, Request::Leave(key("a1")));
        let left = format!("{:?}", Request::Leave(key("a1")));
        assert_eq!(stage.calls(), ["start Xera".to_owned(), left]);
        assert_eq!(stage.shown(cx), (None, Power::Off));
        stage.request(cx, Request::Create);
        let created = format!("{:?}", Request::Create);
        assert_eq!(stage.calls(), ["start Xera".to_owned(), created]);
        assert_eq!(stage.shown(cx).1, Power::On);
    }

    #[gpui::test]
    fn join_requests_stay_in_the_view_until_the_session_ends_and_answers_reach_it(
        cx: &mut TestAppContext,
    ) {
        let stage = Stage::new(cx, Script::default());
        stage.up(cx);
        stage.send(cx, asking("CODE", &["Ash", "Bo"]));
        let asked = |cx: &mut TestAppContext| {
            stage.launcher.read_with(cx, |launcher, _| {
                let view = launcher.multiplayer.view();
                let hosted = view.networks[0].hosted.as_ref();
                let applicants = hosted.map(|hosted| hosted.applicants.iter());
                let names = applicants.map(|listed| listed.map(|applicant| applicant.name.clone()));
                names.map(Iterator::collect::<Vec<_>>)
            })
        };
        assert_eq!(asked(cx), Some(vec!["Ash".to_owned(), "Bo".to_owned()]));
        stage.request(cx, Request::Decide(key("a1"), key("10"), true));
        stage.request(cx, Request::Decide(key("a1"), key("11"), false));
        stage.request(cx, Request::Renew(key("a1")));
        let accepted = format!("Decide({:?}, {:?}, true)", key("a1"), key("10"));
        let declined = format!("Decide({:?}, {:?}, false)", key("a1"), key("11"));
        let renewed = format!("Renew({:?})", key("a1"));
        assert_eq!(stage.calls(), [accepted, declined, renewed]);
        let Update::View(mut ended) = asking("CODE", &["Ash"]) else {
            unreachable!();
        };
        ended.networks[0].on = false;
        stage.send(cx, Update::View(ended));
        assert_eq!(asked(cx), Some(Vec::new()));
        assert!(stage.events().is_empty());
    }

    #[gpui::test]
    fn a_saved_username_reaches_the_network_or_the_resting_list(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        stage.resume(cx);
        stage.up(cx);
        stage
            .launcher
            .update(cx, |launcher, cx| launcher.settings.set_username("Ash", cx));
        cx.run_until_parked();
        assert_eq!(stage.calls(), ["Rename(\"Ash\")"]);
        stage.send(cx, quiet());
        stage
            .launcher
            .update(cx, |launcher, cx| launcher.settings.set_username("Bo", cx));
        cx.run_until_parked();
        assert!(stage.calls().is_empty());
        let own = stage.launcher.read_with(cx, |launcher, _| {
            launcher.multiplayer.view().networks[0].players[0]
                .name
                .clone()
        });
        assert_eq!(own, "Bo");
    }

    #[gpui::test]
    fn a_lost_device_switches_off_and_asks_again(cx: &mut TestAppContext) {
        let stage = Stage::new(cx, Script::default());
        stage.up(cx);
        stage.send(cx, Update::Detached("device gone".to_owned()));
        assert_eq!(stage.shown(cx), (Some("CODE".to_owned()), Power::Off));
        assert_eq!(stage.events(), ["Multiplayer stopped unexpectedly"]);
        assert!(stage.wanted(cx) && stage.asks(cx));
    }

    #[gpui::test]
    fn a_start_that_fails_at_launch_turns_the_wish_off(cx: &mut TestAppContext) {
        let script = Script {
            unprompted: true,
            failure: Some("Multiplayer start failed"),
            stored: vec![network("a1", true)],
            ..Script::default()
        };
        let stage = Stage::new(cx, script);
        stage.set_up(cx);
        assert_eq!(stage.resume(cx), ["start Xera"]);
        assert_eq!(stage.events(), ["Multiplayer start failed"]);
        assert!(!stage.wanted(cx));
        assert!(stage.resume(cx).is_empty());
    }

    #[gpui::test]
    fn the_network_resumes_at_launch_only_when_set_up_with_a_network_on_and_free_of_a_prompt(
        cx: &mut TestAppContext,
    ) {
        let script = |unprompted: bool, on: bool| Script {
            unprompted,
            stored: vec![network("a1", on)],
            ..Script::default()
        };
        let untouched = Stage::new(cx, script(true, true));
        assert!(untouched.resume(cx).is_empty());
        assert!(untouched.asks(cx));

        let prompting = Stage::new(cx, script(false, true));
        prompting.set_up(cx);
        assert!(prompting.resume(cx).is_empty());
        assert!(prompting.asks(cx));
        assert_eq!(prompting.switches(cx), [true]);

        let resting = Stage::new(cx, script(true, false));
        resting.set_up(cx);
        assert!(resting.resume(cx).is_empty());
        assert!(!resting.asks(cx));
        assert_eq!(resting.shown(cx), (Some("CODE".to_owned()), Power::Off));

        let stage = Stage::new(cx, script(true, true));
        stage.set_up(cx);
        assert_eq!(stage.resume(cx), ["start Xera"]);
        assert_eq!(stage.shown(cx), (Some("CODE".to_owned()), Power::On));
        assert!(!stage.asks(cx));
    }
}
