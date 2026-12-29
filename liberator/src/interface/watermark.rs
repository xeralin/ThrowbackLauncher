use std::sync::atomic::{AtomicBool, Ordering};

use super::builds::{Frame, Object, Watermark};
use super::{at, context, mem, quiet};

type Draw = unsafe extern "system" fn(u64, u64, u64, u64) -> u64;
type Update = unsafe extern "win64" fn(u64);

static PENDING: AtomicBool = AtomicBool::new(false);

fn watermark() -> Option<&'static Watermark> {
    context().build.watermark.as_ref()
}

pub fn hook() -> bool {
    match watermark().map(|watermark| &watermark.frame) {
        Some(Frame::Method(method)) => method.hook(frame as Draw as usize),
        _ => true,
    }
}

pub fn request() {
    PENDING.store(true, Ordering::Release);
}

pub fn drawn() {
    if !PENDING.load(Ordering::Acquire) {
        return;
    }
    if let Some(Frame::Global(global)) = watermark().map(|watermark| &watermark.frame) {
        if let Some(this) = mem::pointer(at(*global)) {
            refresh(this);
        }
    }
}

unsafe extern "system" fn frame(this: u64, a: u64, b: u64, c: u64) -> u64 {
    if PENDING.load(Ordering::Acquire) {
        quiet(|| refresh(this));
    }
    let Some(Frame::Method(method)) = watermark().map(|watermark| &watermark.frame) else {
        return 0;
    };
    let original: Draw = core::mem::transmute(method.original());
    original(this, a, b, c)
}

fn refresh(this: u64) {
    let watermark = watermark().unwrap();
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
