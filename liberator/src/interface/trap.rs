use core::arch::global_asm;
use core::cell::UnsafeCell;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

use windows_sys::Win32::Foundation::{
    CloseHandle, EXCEPTION_SINGLE_STEP, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, GetThreadContext, SetThreadContext, CONTEXT,
    CONTEXT_DEBUG_REGISTERS_AMD64, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH,
    EXCEPTION_POINTERS,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThread, GetCurrentThreadId, OpenThread, ResumeThread, Sleep,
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

#[repr(align(16))]
struct Registers(CONTEXT);

struct Thread {
    id: u32,
    handle: OwnedHandle,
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
static ARMING: AtomicBool = AtomicBool::new(false);
static STARTED: Mutex<Vec<Thread>> = Mutex::new(Vec::new());
static NOTED: Condvar = Condvar::new();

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

impl Thread {
    fn open(id: u32) -> Option<Thread> {
        const ACCESS: u32 = THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_SET_CONTEXT;
        let handle = unsafe { OpenThread(ACCESS, 0, id) };
        (!handle.is_null()).then(|| Thread {
            id,
            handle: unsafe { OwnedHandle::from_raw_handle(handle) },
        })
    }

    fn arm_paused(&self) -> bool {
        let handle = self.handle.as_raw_handle();
        unsafe {
            if self.id == GetCurrentThreadId() || SuspendThread(handle) == u32::MAX {
                return true;
            }
            let set = arm(handle);
            ResumeThread(handle);
            set
        }
    }
}

fn arm(thread: HANDLE) -> bool {
    let Registers(context) = &mut Registers(unsafe { core::mem::zeroed() });
    context.ContextFlags = CONTEXT_DEBUG_REGISTERS_AMD64;
    if unsafe { GetThreadContext(thread, context) } == 0 {
        return true;
    }
    let mut set = false;
    for (index, address) in ADDRESSES.iter().enumerate() {
        let address = address.load(Ordering::Relaxed);
        if address == 0 {
            continue;
        }
        let register = match index {
            0 => &mut context.Dr0,
            1 => &mut context.Dr1,
            2 => &mut context.Dr2,
            _ => &mut context.Dr3,
        };
        set |= core::mem::replace(register, address) != address;
        context.Dr7 =
            context.Dr7 & !(0xF << (16 + 4 * index)) & !(3 << (2 * index)) | 1 << (2 * index);
    }
    if set {
        context.ContextFlags = CONTEXT_DEBUG_REGISTERS_AMD64;
        unsafe { SetThreadContext(thread, context) };
    }
    set
}

pub fn arm_threads() {
    ARMING.store(true, Ordering::Release);
    super::spawn(watch);
}

pub fn thread_started() {
    if !ARMING.load(Ordering::Acquire) {
        return;
    }
    if let Ok(mut started) = STARTED.lock() {
        arm(unsafe { GetCurrentThread() });
        started.extend(Thread::open(unsafe { GetCurrentThreadId() }));
        NOTED.notify_one();
    }
}

fn watch() {
    let kept = !arm(unsafe { GetCurrentThread() });
    let running = running();
    let mut started = STARTED.lock().unwrap();
    for thread in running {
        if started.iter().all(|other| other.id != thread.id) {
            thread.arm_paused();
        }
    }
    let mut starting = Vec::new();
    loop {
        starting.append(&mut started);
        drop(started);
        starting.retain(|thread: &Thread| !kept && !thread.arm_paused());
        unsafe { Sleep(1) };
        started = NOTED
            .wait_while(STARTED.lock().unwrap(), |started| {
                starting.is_empty() && started.is_empty()
            })
            .unwrap();
    }
}

fn running() -> Vec<Thread> {
    let mut threads = Vec::new();
    let process = unsafe { GetCurrentProcessId() };
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return threads;
    }
    let mut entry: THREADENTRY32 = unsafe { core::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    let mut more = unsafe { Thread32First(snapshot, &mut entry) };
    while more != 0 {
        if entry.th32OwnerProcessID == process {
            threads.extend(Thread::open(entry.th32ThreadID));
        }
        more = unsafe { Thread32Next(snapshot, &mut entry) };
    }
    unsafe { CloseHandle(snapshot) };
    threads
}
