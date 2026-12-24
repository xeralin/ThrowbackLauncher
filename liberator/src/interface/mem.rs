use core::arch::global_asm;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::ops::Range;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{
    EXCEPTION_ACCESS_VIOLATION, EXCEPTION_GUARD_PAGE, EXCEPTION_IN_PAGE_ERROR,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    WriteProcessMemory, CONTEXT, EXCEPTION_RECORD,
};
use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualFree, MEM_COMMIT, MEM_PRIVATE, MEM_RELEASE, MEM_RESERVE,
    PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, OpenProcess, PROCESS_VM_OPERATION, PROCESS_VM_WRITE,
};

use crate::own::{self, HEAPS};

const CHUNK: usize = 1 << 18;
const WINDOW: usize = 1 << 12;
const OBJECT: u64 = 0x100;
const USER_SPACE: Range<u64> = 0x10000..0x7FFF_FFFF_0000;

global_asm!(
    ".globl interface_guarded",
    "interface_guarded:",
    ".globl interface_copy",
    "interface_copy:",
    "mov r10, rsi",
    "mov r11, rdi",
    "cmp r8, 8",
    "je 2f",
    "cmp r8, 4",
    "je 3f",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    "rep movsb",
    "mov rsi, r10",
    "mov rdi, r11",
    "mov eax, 1",
    "ret",
    "2:",
    "mov rax, [rdx]",
    "mov [rcx], rax",
    "mov eax, 1",
    "ret",
    "3:",
    "mov eax, [rdx]",
    "mov [rcx], eax",
    "mov eax, 1",
    "ret",
    ".globl interface_or",
    "interface_or:",
    "mov r10, rsi",
    "mov r11, rdi",
    "lock or dword ptr [rcx], edx",
    "mov eax, 1",
    "ret",
    ".globl interface_and",
    "interface_and:",
    "mov r10, rsi",
    "mov r11, rdi",
    "lock and dword ptr [rcx], edx",
    "mov eax, 1",
    "ret",
    ".globl interface_swap",
    "interface_swap:",
    "mov r10, rsi",
    "mov r11, rdi",
    "mov rax, rdx",
    "lock cmpxchg [rcx], r8",
    "sete al",
    "movzx eax, al",
    "add eax, 1",
    "ret",
    ".globl interface_find",
    "interface_find:",
    "mov r10, rsi",
    "mov r11, rdi",
    "2:",
    "cmp rcx, rdx",
    "jae 3f",
    "mov rax, [rcx]",
    "add rcx, 8",
    "cmp rax, r8",
    "je 4f",
    "cmp rax, r9",
    "jne 2b",
    "4:",
    "lea rax, [rcx - 8]",
    "ret",
    "3:",
    "mov eax, 1",
    "ret",
    ".globl interface_guarded_end",
    "interface_guarded_end:",
    ".globl interface_fault",
    "interface_fault:",
    "mov rsi, r10",
    "mov rdi, r11",
    "xor eax, eax",
    "ret",
    ".globl interface_try",
    "interface_try:",
    "push rbx",
    "push rbp",
    "push rsi",
    "push rdi",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "sub rsp, 0xC8",
    "movaps [rsp + 0x20], xmm6",
    "movaps [rsp + 0x30], xmm7",
    "movaps [rsp + 0x40], xmm8",
    "movaps [rsp + 0x50], xmm9",
    "movaps [rsp + 0x60], xmm10",
    "movaps [rsp + 0x70], xmm11",
    "movaps [rsp + 0x80], xmm12",
    "movaps [rsp + 0x90], xmm13",
    "movaps [rsp + 0xA0], xmm14",
    "movaps [rsp + 0xB0], xmm15",
    "mov [r8], rsp",
    "mov rax, rcx",
    "mov rcx, rdx",
    "call rax",
    "mov eax, 1",
    "jmp 2f",
    ".globl interface_try_fault",
    "interface_try_fault:",
    "xor eax, eax",
    "2:",
    "movaps xmm6, [rsp + 0x20]",
    "movaps xmm7, [rsp + 0x30]",
    "movaps xmm8, [rsp + 0x40]",
    "movaps xmm9, [rsp + 0x50]",
    "movaps xmm10, [rsp + 0x60]",
    "movaps xmm11, [rsp + 0x70]",
    "movaps xmm12, [rsp + 0x80]",
    "movaps xmm13, [rsp + 0x90]",
    "movaps xmm14, [rsp + 0xA0]",
    "movaps xmm15, [rsp + 0xB0]",
    "add rsp, 0xC8",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rdi",
    "pop rsi",
    "pop rbp",
    "pop rbx",
    "ret",
);

extern "C" {
    fn interface_copy(to: *mut u8, from: *const u8, len: usize) -> u32;
    fn interface_or(address: u64, bits: u32) -> u32;
    fn interface_and(address: u64, bits: u32) -> u32;
    fn interface_swap(address: u64, old: u64, new: u64) -> u32;
    fn interface_find(start: u64, end: u64, first: u64, second: u64) -> u64;
    fn interface_try(
        work: unsafe extern "C" fn(*mut c_void),
        data: *mut c_void,
        stack: *mut u64,
    ) -> u32;
    static interface_guarded: u8;
    static interface_guarded_end: u8;
    static interface_fault: u8;
    static interface_try_fault: u8;
}

static WRITER: AtomicIsize = AtomicIsize::new(0);
static BUFFER: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static TRIES: [Try; 8] = [const {
    Try {
        thread: AtomicU32::new(0),
        stack: AtomicU64::new(0),
    }
}; 8];

struct Try {
    thread: AtomicU32,
    stack: AtomicU64,
}

pub trait Plain: Copy {}
impl Plain for u8 {}
impl Plain for u16 {}
impl Plain for u32 {}
impl Plain for u64 {}
impl Plain for i32 {}
impl Plain for f32 {}
impl<T: Plain, const N: usize> Plain for [T; N] {}

pub struct Region {
    pub base: u64,
    pub size: usize,
    pub allocation: u64,
    pub committed: bool,
    pub readable: bool,
    pub heap: bool,
}

pub fn init() {
    let writer = unsafe {
        OpenProcess(
            PROCESS_VM_OPERATION | PROCESS_VM_WRITE,
            0,
            GetCurrentProcessId(),
        )
    };
    WRITER.store(writer as isize, Ordering::Relaxed);
}

pub fn read<T: Plain>(address: u64) -> Option<T> {
    let mut value = MaybeUninit::<T>::uninit();
    let copied = unsafe {
        interface_copy(
            value.as_mut_ptr().cast(),
            address as *const u8,
            size_of::<T>(),
        )
    };
    (copied != 0).then(|| unsafe { value.assume_init() })
}

pub fn readable(address: u64, len: u64) -> bool {
    plausible(address)
        && region(address).is_some_and(|region| {
            region.readable && address + len <= region.base + region.size as u64
        })
}

pub fn pointer(address: u64) -> Option<u64> {
    read::<u64>(address).filter(|&value| plausible(value))
}

pub fn plausible(value: u64) -> bool {
    USER_SPACE.contains(&value) && value & 7 == 0
}

pub fn write<T: Plain>(address: u64, value: T) -> bool {
    unsafe {
        interface_copy(
            address as *mut u8,
            (&raw const value).cast(),
            size_of::<T>(),
        ) != 0
    }
}

pub fn copy(address: u64, out: &mut [u8]) -> bool {
    unsafe { interface_copy(out.as_mut_ptr(), address as *const u8, out.len()) != 0 }
}

pub fn set(address: u64, bits: u32) -> bool {
    unsafe { interface_or(address, bits) != 0 }
}

pub fn clear(address: u64, bits: u32) -> bool {
    unsafe { interface_and(address, !bits) != 0 }
}

pub fn swap(address: u64, old: u64, new: u64) -> Option<bool> {
    match unsafe { interface_swap(address, old, new) } {
        0 => None,
        done => Some(done == 2),
    }
}

pub fn patch(address: u64, bytes: &[u8]) -> bool {
    let mut written = 0;
    let done = unsafe {
        WriteProcessMemory(
            WRITER.load(Ordering::Relaxed) as *mut c_void,
            address as *const c_void,
            bytes.as_ptr().cast(),
            bytes.len(),
            &mut written,
        )
    };
    done != 0 && written == bytes.len()
}

pub fn class_copy(class: u64) -> Option<u64> {
    const LEN: usize = 0x800;
    let memory = unsafe {
        VirtualAlloc(
            core::ptr::null(),
            0x1000,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    if memory.is_null() {
        return None;
    }
    let table = unsafe { core::slice::from_raw_parts_mut(memory.cast::<u8>(), LEN) };
    if !copy(class - 0x10, table) {
        unsafe { VirtualFree(memory, 0, MEM_RELEASE) };
        return None;
    }
    Some(memory as u64 + 0x10)
}

pub fn attempt<F: FnMut()>(mut work: F) -> bool {
    unsafe extern "C" fn run<F: FnMut()>(work: *mut c_void) {
        (*work.cast::<F>())();
    }
    let thread = unsafe { GetCurrentThreadId() };
    let Some(slot) = TRIES.iter().find(|slot| {
        slot.thread
            .compare_exchange(0, thread, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }) else {
        return false;
    };
    let done = unsafe { interface_try(run::<F>, (&raw mut work).cast(), slot.stack.as_ptr()) };
    slot.stack.store(0, Ordering::Relaxed);
    slot.thread.store(0, Ordering::Relaxed);
    done != 0
}

pub fn region(address: u64) -> Option<Region> {
    let found = own::region(address)?;
    Some(Region {
        base: found.BaseAddress as u64,
        size: found.RegionSize,
        allocation: found.AllocationBase as u64,
        committed: found.State == MEM_COMMIT,
        readable: found.State == MEM_COMMIT
            && matches!(
                found.Protect,
                PAGE_READWRITE
                    | PAGE_READONLY
                    | PAGE_EXECUTE_READ
                    | PAGE_EXECUTE_READWRITE
                    | PAGE_WRITECOPY
            ),
        heap: found.State == MEM_COMMIT
            && found.Type == MEM_PRIVATE
            && found.Protect == PAGE_READWRITE,
    })
}

fn thread() -> [u64; 2] {
    let marker = 0u8;
    let block: u64;
    unsafe {
        core::arch::asm!(
            "mov {}, gs:[0x30]",
            out(reg) block,
            options(nostack, readonly, preserves_flags)
        );
    }
    [&raw const marker as u64, block]
        .map(|inside| region(inside).map_or(0, |region| region.allocation))
}

fn kernel_stack(region: &Region, stamp: u64) -> bool {
    let end = region.base + region.size as u64;
    let mut at = end - region.size.min(own::TOP) as u64;
    for _ in 0..own::SAVED {
        at = unsafe { interface_find(at, end, stamp, stamp) };
        if at <= 1 {
            return false;
        }
        at += 8;
    }
    true
}

fn regions(range: Range<u64>) -> impl Iterator<Item = Range<u64>> {
    let mut address = range.start;
    let thread = thread();
    let stamp = own::stamp();
    core::iter::from_fn(move || {
        while address < range.end {
            let region = region(address)?;
            let start = address.max(region.base);
            address = region.base + region.size as u64;
            if region.heap
                && !thread.contains(&region.allocation)
                && !own::holds(region.base)
                && !kernel_stack(&region, stamp)
            {
                return Some(start..address.min(range.end));
            }
        }
        None
    })
}

pub fn each(offset: u64, first: u64, second: u64, mut found: impl FnMut(u64)) {
    each_region(HEAPS, offset, first, second, |hit, _| found(hit));
}

pub fn objects(first: u64, second: u64, mut found: impl FnMut(u64, u64)) {
    each_region(HEAPS, 0, first, second, |object, region| {
        if object + OBJECT > region.end {
            return;
        }
        if let Some(next) = read::<u64>(object + 8).filter(|&next| readable(next, 8)) {
            found(object, next);
        }
    });
}

fn each_region(
    range: Range<u64>,
    offset: u64,
    first: u64,
    second: u64,
    mut found: impl FnMut(u64, &Range<u64>),
) {
    for region in regions(range) {
        let mut at = region.start + offset;
        loop {
            let hit = unsafe { interface_find(at, region.end.saturating_sub(7), first, second) };
            if hit <= 1 {
                break;
            }
            found(hit - offset, &region);
            at = hit + 8;
        }
    }
}

pub fn scan(window: usize, mut found: impl FnMut(u64, &[u8], usize)) {
    let Ok(mut chunk) = BUFFER.try_lock() else {
        return;
    };
    chunk.resize(CHUNK + WINDOW, 0);
    let window = window.min(WINDOW);
    for region in regions(HEAPS) {
        let mut at = region.start;
        while at < region.end {
            let len = ((region.end - at) as usize).min(CHUNK + window);
            if !copy(at, &mut chunk[..len]) {
                break;
            }
            found(at, &chunk[..len], len.min(CHUNK));
            at += CHUNK as u64;
        }
    }
}

pub(super) unsafe fn recover(record: &EXCEPTION_RECORD, context: &mut CONTEXT) -> bool {
    let fault = matches!(
        record.ExceptionCode,
        EXCEPTION_ACCESS_VIOLATION | EXCEPTION_IN_PAGE_ERROR | EXCEPTION_GUARD_PAGE
    );
    let guarded = &raw const interface_guarded as u64..&raw const interface_guarded_end as u64;
    if fault && guarded.contains(&context.Rip) {
        context.Rip = &raw const interface_fault as u64;
        return true;
    }
    if record.ExceptionCode != EXCEPTION_ACCESS_VIOLATION {
        return false;
    }
    let thread = GetCurrentThreadId();
    let stack = TRIES
        .iter()
        .filter(|slot| slot.thread.load(Ordering::Relaxed) == thread)
        .map(|slot| slot.stack.load(Ordering::Relaxed))
        .filter(|&stack| stack != 0)
        .min();
    if let Some(stack) = stack {
        context.Rsp = stack;
        context.Rip = &raw const interface_try_fault as u64;
    }
    stack.is_some()
}
