use std::sync::atomic::{AtomicBool, Ordering};

use super::{at, context, mem, CONTEXT};

const NOBODY: u32 = 2;

type Step = unsafe extern "system" fn(u64);
type Find = unsafe extern "system" fn(u64, u64) -> u64;
type Score = unsafe extern "system" fn(u64, bool);

static ENDED: AtomicBool = AtomicBool::new(false);

pub fn enable() {
    if let Some(end) = &context().build.end_match {
        end.step.hook(step as *const () as usize);
    }
}

pub fn end_match(ended: bool) -> bool {
    let known = CONTEXT
        .get()
        .is_some_and(|context| context.build.end_match.is_some());
    if known {
        ENDED.store(ended, Ordering::Relaxed);
    }
    known
}

unsafe extern "system" fn step(node: u64) {
    if !ENDED.load(Ordering::Relaxed) {
        return;
    }
    ENDED.store(false, Ordering::Relaxed);
    let Some(end) = &context().build.end_match else {
        return;
    };
    let (Some(manager), Some(class)) = (mem::pointer(at(end.manager)), mem::pointer(at(end.mode)))
    else {
        return;
    };
    let find: Find = core::mem::transmute(at(end.find) as usize);
    let score: Score = core::mem::transmute(at(end.score) as usize);
    let complete: Step = core::mem::transmute(at(end.complete) as usize);
    let mode = find(node, class);
    let rounds = mode + u64::from(end.rounds);
    let Some(planned) = mem::read::<u32>(rounds) else {
        return;
    };
    mem::write(manager + u64::from(end.winner), NOBODY);
    mem::write(rounds, 0u32);
    score(mode, true);
    mem::write(rounds, planned);
    complete(node);
}
