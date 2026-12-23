use core::ffi::CStr;

use windows_sys::w;
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ,
};

pub struct Args {
    pub port: u16,
    pub accent: Option<u32>,
    pub event_backgrounds: bool,
}

fn shared() -> Option<String> {
    unsafe {
        let section = OpenFileMappingW(FILE_MAP_READ, 0, w!("LiberatorOptions"));
        let view = MapViewOfFile(section, FILE_MAP_READ, 0, 0, 0);
        CloseHandle(section);
        if view.Value.is_null() {
            return None;
        }
        let text = CStr::from_ptr(view.Value.cast()).to_string_lossy().into();
        UnmapViewOfFile(view);
        Some(text)
    }
}

pub fn read() -> Option<Args> {
    let text = shared()?;
    let value = |name| text.split_whitespace().skip_while(|n| *n != name).nth(1);
    Some(Args {
        port: value("--runtime")?.parse().ok()?,
        accent: value("--accent").and_then(|accent| u32::from_str_radix(accent, 16).ok()),
        event_backgrounds: value("--event-backgrounds") == Some("1"),
    })
}
