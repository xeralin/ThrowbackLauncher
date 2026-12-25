pub struct Build {
    pub image_size: u32,
    pub patches: &'static [Patch],
    pub pages: Option<Pages>,
    pub flash: Option<Flash>,
    pub tree: Option<Tree>,
    pub hunt: Option<Hunt>,
    pub events: Option<Events>,
    pub watermark: Option<Watermark>,
}

pub struct Pages {
    pub step: u32,
    pub prologue: &'static [u8],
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
    pub colors: Colors,
    pub upper: i32,
    pub kids: i32,
    pub third: i32,
    pub repaint: u64,
}

pub enum Colors {
    Old { class2: u32 },
    New { class: u32, class2: u32 },
}

pub struct Flash {
    pub node: u32,
    pub string: u32,
    pub objects: u32,
    pub movie: u32,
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
}

pub enum TreeHook {
    Builder(u32),
    Fill(u32),
}

pub struct Hunt {
    pub unlock: Option<Unlock>,
    pub start: Option<Start>,
    pub lone_wolf: Option<LoneWolf>,
    pub network: Option<Network>,
    pub flows: Option<Flows>,
}

pub struct Unlock {
    pub class: u32,
    pub slot: u32,
    pub slot2: Option<u32>,
    pub none: u32,
    pub class2: Option<(u32, u32)>,
}

pub enum LoneWolf {
    Jump(u32, u32),
    NotEqual(u32),
}

pub enum Start {
    Request {
        at: u32,
        from: u32,
        to: u32,
    },
    Session {
        at: u32,
        params: u32,
    },
    Card {
        at: u32,
        to: u32,
    },
    Local {
        at: u32,
        kind: u32,
        to: u32,
        mode: Register,
    },
}

pub enum Register {
    Rbx,
    R14,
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
    pub hook: u32,
    pub object: Object,
    pub vtable: u32,
    pub update: u32,
}

pub enum Object {
    Pointer(u32),
    Inline { ready: u32, offset: u32 },
}
include!("../tables/interface.rs");
