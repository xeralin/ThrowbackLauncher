use core::arch::global_asm;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows_sys::Win32::Foundation::{
    EXCEPTION_ACCESS_VIOLATION, EXCEPTION_GUARD_PAGE, EXCEPTION_IN_PAGE_ERROR,
};
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_RECORD};
use windows_sys::Win32::System::Memory::MEM_COMMIT;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

use crate::own;
pub use crate::own::USER_SPACE;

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
    pub committed: bool,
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
        committed: found.State == MEM_COMMIT,
    })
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
