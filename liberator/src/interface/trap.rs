use core::arch::global_asm;
use core::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{CloseHandle, EXCEPTION_SINGLE_STEP, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, GetThreadContext, SetThreadContext, CONTEXT,
    CONTEXT_DEBUG_REGISTERS_AMD64, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
    EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId, OpenThread, ResumeThread,
    SuspendThread, THREAD_GET_CONTEXT, THREAD_SET_CONTEXT, THREAD_SUSPEND_RESUME,
};

use super::mem;

const RESUME: u32 = 0x10000;
const DEPTH: usize = 32;

global_asm!(
    ".globl interface_return",
    "interface_return:",
    "sub rsp, 0x40",
    "mov [rsp + 0x20], rax",
    "movups [rsp + 0x28], xmm0",
    "call {returned}",
    "mov r11, rax",
    "movups xmm0, [rsp + 0x28]",
    "mov rax, [rsp + 0x20]",
    "add rsp, 0x40",
    "jmp r11",
    returned = sym returned,
);

extern "C" {
    static interface_return: u8;
}

struct Pending {
    thread: AtomicU32,
    depth: UnsafeCell<usize>,
    calls: UnsafeCell<[(u64, u64); DEPTH]>,
}

unsafe impl Sync for Pending {}

static PENDING: [Pending; 256] = [const {
    Pending {
        thread: AtomicU32::new(0),
        depth: UnsafeCell::new(0),
        calls: UnsafeCell::new([(0, 0); DEPTH]),
    }
}; 256];
static ADDRESSES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static ARMED: [AtomicU32; 1024] = [const { AtomicU32::new(0) }; 1024];
static ARMED_LEN: AtomicUsize = AtomicUsize::new(0);
static ARMING: AtomicBool = AtomicBool::new(false);

pub fn install() {
    unsafe { AddVectoredExceptionHandler(1, Some(handler)) };
}

pub fn set(index: usize, address: u64) {
    ADDRESSES[index].store(address, Ordering::Relaxed);
}

pub fn set_return(address: u64) {
    set(0, address);
}

unsafe extern "system" fn handler(info: *mut EXCEPTION_POINTERS) -> i32 {
    let record = &*(*info).ExceptionRecord;
    let context = &mut *(*info).ContextRecord;
    let handled = if record.ExceptionCode == EXCEPTION_SINGLE_STEP {
        reached(record.ExceptionAddress as u64, context)
    } else {
        mem::recover(record, context)
    };
    if handled {
        EXCEPTION_CONTINUE_EXECUTION
    } else {
        EXCEPTION_CONTINUE_SEARCH
    }
}

unsafe fn reached(address: u64, context: &mut CONTEXT) -> bool {
    let Some(index) = ADDRESSES
        .iter()
        .position(|at| at.load(Ordering::Relaxed) == address)
    else {
        return false;
    };
    context.Dr6 = 0;
    let returns = index == 0;
    if returns {
        after_return(context);
    }
    if returns || super::reached(address, context) {
        context.EFlags |= RESUME;
    }
    true
}

unsafe fn after_return(context: &mut CONTEXT) {
    let stub = &raw const interface_return as u64;
    let back = context.Rsp as *mut u64;
    if *back == stub && super::context().build.pages.is_none() {
        return;
    }
    let Some(pending) = pending(true) else {
        return;
    };
    let depth = &mut *pending.depth.get();
    if *depth < DEPTH {
        (*pending.calls.get())[*depth] = (context.Rcx, *back);
        *depth += 1;
        *back = stub;
    }
}

fn pending(claim: bool) -> Option<&'static Pending> {
    let thread = unsafe { GetCurrentThreadId() };
    let own = PENDING
        .iter()
        .find(|slot| slot.thread.load(Ordering::Relaxed) == thread);
    if own.is_some() || !claim {
        return own;
    }
    PENDING.iter().find(|slot| {
        slot.thread
            .compare_exchange(0, thread, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    })
}

extern "C" fn returned() -> u64 {
    let Some(pending) = pending(false) else {
        return 0;
    };
    let (object, back) = unsafe {
        let depth = &mut *pending.depth.get();
        *depth -= 1;
        (*pending.calls.get())[*depth]
    };
    let _ = std::panic::catch_unwind(|| super::returned(object));
    back
}

fn arm(context: &mut CONTEXT) {
    for (index, address) in ADDRESSES.iter().enumerate() {
        let address = address.load(Ordering::Relaxed);
        if address == 0 {
            continue;
        }
        match index {
            0 => context.Dr0 = address,
            1 => context.Dr1 = address,
            2 => context.Dr2 = address,
            _ => context.Dr3 = address,
        }
        context.Dr7 =
            context.Dr7 & !(0xF << (16 + 4 * index)) & !(3 << (2 * index)) | 1 << (2 * index);
    }
}

fn armed(thread: u32) -> bool {
    let len = ARMED_LEN.load(Ordering::Relaxed).min(ARMED.len());
    ARMED[..len]
        .iter()
        .any(|known| known.load(Ordering::Relaxed) == thread)
}

fn remember(thread: u32) {
    if armed(thread) {
        return;
    }
    let index = ARMED_LEN.fetch_add(1, Ordering::Relaxed);
    match ARMED.get(index) {
        Some(slot) => slot.store(thread, Ordering::Relaxed),
        None => ARMED_LEN.store(ARMED.len(), Ordering::Relaxed),
    }
}

pub fn arm_current() {
    if !ARMING.load(Ordering::Acquire) {
        return;
    }
    let mut context: CONTEXT = unsafe { core::mem::zeroed() };
    context.ContextFlags = CONTEXT_DEBUG_REGISTERS_AMD64;
    unsafe {
        if GetThreadContext(GetCurrentThread(), &mut context) == 0 {
            return;
        }
        arm(&mut context);
        context.ContextFlags = CONTEXT_DEBUG_REGISTERS_AMD64;
        if SetThreadContext(GetCurrentThread(), &context) != 0 {
            remember(GetCurrentThreadId());
        }
    }
}

pub fn arm_others() {
    ARMING.store(true, Ordering::Release);
    if ARMED_LEN.load(Ordering::Relaxed) >= ARMED.len() {
        return;
    }
    let (process, current) = unsafe { (GetCurrentProcessId(), GetCurrentThreadId()) };
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return;
    }
    let mut entry: THREADENTRY32 = unsafe { core::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    let mut more = unsafe { Thread32First(snapshot, &mut entry) };
    while more != 0 {
        let thread = entry.th32ThreadID;
        if entry.th32OwnerProcessID == process && thread != current && !armed(thread) {
            arm_thread(thread);
        }
        more = unsafe { Thread32Next(snapshot, &mut entry) };
    }
    unsafe { CloseHandle(snapshot) };
}

fn arm_thread(thread: u32) {
    let handle = unsafe {
        OpenThread(
            THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_SET_CONTEXT,
            0,
            thread,
        )
    };
    if handle.is_null() {
        return;
    }
    let mut set = false;
    unsafe {
        if SuspendThread(handle) != u32::MAX {
            let mut context: CONTEXT = core::mem::zeroed();
            context.ContextFlags = CONTEXT_DEBUG_REGISTERS_AMD64;
            if GetThreadContext(handle, &mut context) != 0 {
                arm(&mut context);
                context.ContextFlags = CONTEXT_DEBUG_REGISTERS_AMD64;
                set = SetThreadContext(handle, &context) != 0;
            }
            ResumeThread(handle);
        }
        CloseHandle(handle);
    }
    if set {
        remember(thread);
    }
}
