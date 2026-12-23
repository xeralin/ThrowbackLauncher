pub struct Build {
    pub image_size: u32,
    pub pages: Option<Pages>,
    pub flash: Option<Flash>,
    pub tree: Option<Tree>,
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
    pub upper: i32,
    pub kids: i32,
    pub third: i32,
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
    pub portal: Option<u32>,
    pub drop: &'static [u32],
    pub hook: TreeHook,
    pub notice: Option<u32>,
}

pub enum TreeHook {
    Builder(u32),
    Fill(u32),
}

include!("../tables/interface.rs");
