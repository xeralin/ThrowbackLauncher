use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::CONTEXT;

use super::builds::{Object, Watermark};
use super::{at, mem};

type Update = unsafe extern "win64" fn(u64);

static PENDING: AtomicBool = AtomicBool::new(false);

pub fn request() {
    PENDING.store(true, Ordering::Release);
}

pub fn frame(watermark: &Watermark, context: &CONTEXT) {
    if !PENDING.load(Ordering::Acquire) {
        return;
    }
    let this = context.Rcx;
    let object = match watermark.object {
        Object::Pointer(field) => mem::pointer(this + u64::from(field)),
        Object::Inline { ready, offset } => mem::read::<u8>(this + u64::from(ready))
            .filter(|&ready| ready != 0)
            .map(|_| this + u64::from(offset)),
    };
    let Some(object) =
        object.filter(|&object| mem::read::<u64>(object) == Some(at(watermark.vtable)))
    else {
        return;
    };
    if PENDING.swap(false, Ordering::AcqRel) {
        let update: Update = unsafe { core::mem::transmute(at(watermark.update) as usize) };
        mem::attempt(|| unsafe { update(object) });
    }
}
