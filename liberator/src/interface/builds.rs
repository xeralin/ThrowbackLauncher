use super::{at, mem};

pub struct Build {
    pub image_size: u32,
    pub patches: &'static [Patch],
    pub pages: Option<Pages>,
    pub flash: Option<Flash>,
    pub tree: Option<Tree>,
    pub hunt: Option<Hunt>,
    pub events: Option<Events>,
    pub watermark: Option<Watermark>,
    pub quit: Option<Quit>,
    pub intro: Option<Intro>,
    pub end_match: Option<EndMatch>,
}

const EMPTY: Build = Build {
    image_size: 0,
    patches: &[],
    pages: None,
    flash: None,
    tree: None,
    hunt: None,
    events: None,
    watermark: None,
    quit: None,
    intro: None,
    end_match: None,
};

pub struct Method {
    pub function: u32,
    pub slots: &'static [u32],
}

impl Method {
    pub fn original(&self) -> usize {
        at(self.function) as usize
    }

    pub fn hook(&self, hook: usize) -> bool {
        self.slots
            .iter()
            .all(|&slot| mem::replace(at(slot), at(self.function), hook as u64))
    }
}

pub struct Animation {
    pub start: Method,
    pub restart: Method,
    pub assign: Method,
}

pub struct Pages {
    pub show: Method,
    pub tint: Method,
    pub label_tint: Method,
    pub blend: Option<Animation>,
    pub multiply: Option<Method>,
    pub state: u32,
    pub document: u32,
    pub root_slot: u32,
    pub layout: Option<u32>,
    pub built: u32,
    pub recompute: Option<u32>,
    pub dirty: u32,
    pub element: u32,
    pub label: u32,
    pub tab_button: u32,
    pub container: u32,
    pub label_text: u32,
    pub label_via: Option<u32>,
    pub label_wide: bool,
    pub upper: i32,
    pub kids: i32,
    pub third: i32,
}

pub struct Flash {
    pub node: u32,
    pub string: u32,
    pub draw: u32,
    pub tabs_off: u32,
    pub home: bool,
}

pub struct Tree {
    pub root: u32,
    pub multiplayer: Option<u32>,
    pub custom_game: u32,
    pub local_portal: Option<u32>,
    pub kids: u32,
    pub ids: Option<u32>,
    pub portal: Option<u32>,
    pub drop: &'static [u32],
    pub hook: TreeHook,
    pub notice: Option<u32>,
    pub shortcut: Option<Shortcut>,
}

pub struct Shortcut {
    pub slot: u32,
    pub start: u32,
    pub callback: u32,
    pub open: u32,
}

pub enum TreeHook {
    Builder(Method),
    Fill(u32),
}

pub struct Hunt {
    pub locks: &'static [Lock],
    pub session: Option<Method>,
    pub card: Option<Card>,
    pub network: Option<Network>,
    pub flows: Option<Flows>,
}

pub struct Lock {
    pub slot: u32,
    pub locked: u32,
    pub open: u32,
}

pub struct Card {
    pub open: Method,
    pub chosen: u32,
    pub start: u32,
}

pub struct Network {
    pub manager: u32,
    pub home: Home,
    pub params: u32,
    pub start: u32,
    pub release: Option<u32>,
    pub old: bool,
    pub result: bool,
}

pub enum Home {
    Function(u32),
    List(u32),
}

pub struct Flows {
    pub service: u32,
    pub array: u32,
    pub strategy: u32,
    pub lone_wolf: u32,
    pub operations: u32,
}

pub struct Events {
    pub patches: &'static [Patch],
    pub root: u32,
    pub chain: u32,
    pub holder: u32,
    pub map: u32,
    pub field: u32,
    pub session: Option<Session>,
    pub tree: bool,
    pub gate: Option<Gate>,
    pub backgrounds: &'static [&'static str],
    pub playlists: &'static [&'static str],
}

pub struct Patch {
    pub at: u32,
    pub expect: &'static [u8],
    pub bytes: &'static [u8],
}

pub struct Session {
    pub next: u32,
    pub access: u32,
    pub inner: u32,
    pub field: u32,
    pub flags: u32,
    pub expiry: u32,
    pub ticket: u32,
    pub accessor: Option<u32>,
    pub online: Option<Online>,
}

pub struct Online {
    pub service: u32,
    pub slot: u32,
    pub callers: &'static [u32],
}

pub struct Gate {
    pub location: u32,
    pub name: u32,
    pub slot: u32,
    pub helper: u32,
    pub caller: u32,
}

pub struct Watermark {
    pub frame: Frame,
    pub object: Object,
    pub vtable: u32,
    pub update: u32,
}

pub enum Frame {
    Method(Method),
    Global(u32),
}

pub enum Object {
    Pointer(u32),
    Inline { ready: u32, offset: u32 },
}

pub struct EndMatch {
    pub step: Method,
    pub manager: u32,
    pub winner: u32,
    pub mode: u32,
    pub find: u32,
    pub rounds: u32,
    pub score: u32,
    pub complete: u32,
}

pub struct Quit {
    pub key_slot: u32,
    pub on_key: u32,
    pub play_slot: u32,
    pub play_blocks: u32,
    pub moving: u32,
}

pub struct Intro {
    pub ended: Method,
    pub load_tab: u32,
    pub menu: u32,
    pub open: u32,
    pub loader: u32,
}
include!("../tables/interface.rs");
