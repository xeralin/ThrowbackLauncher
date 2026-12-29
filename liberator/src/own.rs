use core::alloc::{GlobalAlloc, Layout};
use core::arch::global_asm;
use core::ffi::c_void;
use core::ops::Range;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};

use windows_sys::Win32::Foundation::{HANDLE, HMODULE};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Memory::{
    GetProcessHeap, HeapAlloc, HeapCreate, HeapDestroy, HeapFree, VirtualAlloc, VirtualFree,
    VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_PRIVATE, MEM_RELEASE, MEM_RESERVE,
    PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId};

pub const HEAPS: Range<u64> = 0x10000..0x7FF0_0000_0000;
pub const TOP: usize = 0x4000;
pub const SAVED: usize = 4;
const STAMP: u64 = 0xC3A5_7E19_D4B2_86F1;
const RESERVE: usize = 256 << 20;
const LARGE: usize = 256 << 10;
const ALIGN: usize = 16;

global_asm!(
    ".globl own_call",
    "own_call:",
    "push rbx",
    "push rbp",
    "push rsi",
    "push rdi",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "sub rsp, 0x28",
    "mov rax, rcx",
    "mov rcx, rdx",
    "mov rdx, r8",
    "mov r8, r9",
    "mov r9, [rsp + 0x90]",
    "mov r10, [rsp + 0x98]",
    "mov [rsp + 0x20], r10",
    "mov rbx, {stamp}",
    "xor rbx, gs:[0x48]",
    "mov rbp, rbx",
    "mov rsi, rbx",
    "mov rdi, rbx",
    "mov r12, rbx",
    "mov r13, rbx",
    "mov r14, rbx",
    "mov r15, rbx",
    "call rax",
    "add rsp, 0x28",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rdi",
    "pop rsi",
    "pop rbp",
    "pop rbx",
    "ret",
    stamp = const STAMP,
);

extern "C" {
    fn own_call(
        function: *const c_void,
        first: u64,
        second: u64,
        third: u64,
        fourth: u64,
        fifth: u64,
    ) -> u64;
}

pub struct Memory;

struct Area {
    start: AtomicU64,
    end: AtomicU64,
}

impl Area {
    const fn new() -> Area {
        Area {
            start: AtomicU64::new(0),
            end: AtomicU64::new(0),
        }
    }

    fn holds(&self, address: u64) -> bool {
        (self.start.load(Ordering::Relaxed)..self.end.load(Ordering::Relaxed)).contains(&address)
    }

    fn set(&self, range: Range<u64>) {
        self.start.store(range.start, Ordering::Relaxed);
        self.end.store(range.end, Ordering::Relaxed);
    }
}

static HEAP: AtomicIsize = AtomicIsize::new(0);
static ARENA: Area = Area::new();
static IMAGE: Area = Area::new();
static BLOCKS: [Area; 64] = [const { Area::new() }; 64];
static THREAD: [Area; 3] = [const { Area::new() }; 3];

fn heap() -> HANDLE {
    let handle = HEAP.load(Ordering::Relaxed);
    if handle != 0 {
        return handle as HANDLE;
    }
    let created = unsafe { HeapCreate(0, 0, RESERVE) };
    let chosen = if created.is_null() {
        unsafe { GetProcessHeap() }
    } else {
        created
    };
    match HEAP.compare_exchange(0, chosen as isize, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => {
            if !created.is_null() {
                ARENA.set(allocation(created as u64));
            }
            chosen
        }
        Err(other) => {
            if !created.is_null() {
                unsafe { HeapDestroy(created) };
            }
            other as HANDLE
        }
    }
}

fn small(layout: Layout) -> bool {
    layout.size() < LARGE && layout.align() <= ALIGN
}

unsafe impl GlobalAlloc for Memory {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if small(layout) {
            let block = HeapAlloc(heap(), 0, layout.size());
            if !block.is_null() || ARENA.end.load(Ordering::Relaxed) == 0 {
                return block.cast();
            }
        }
        let block = VirtualAlloc(
            core::ptr::null(),
            layout.size(),
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if !block.is_null() {
            let start = block as u64;
            let free = BLOCKS.iter().find(|slot| {
                slot.start
                    .compare_exchange(0, start, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            });
            if let Some(slot) = free {
                slot.end
                    .store(start + layout.size() as u64, Ordering::Relaxed);
            }
        }
        block.cast()
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        let address = block as u64;
        if ARENA.holds(address) || small(layout) && ARENA.end.load(Ordering::Relaxed) == 0 {
            HeapFree(heap(), 0, block.cast());
            return;
        }
        if let Some(slot) = BLOCKS
            .iter()
            .find(|slot| slot.start.load(Ordering::Relaxed) == address)
        {
            slot.end.store(0, Ordering::Relaxed);
            slot.start.store(0, Ordering::Relaxed);
        }
        VirtualFree(block.cast(), 0, MEM_RELEASE);
    }
}

pub fn image(module: HMODULE) {
    IMAGE.set(allocation(module as u64));
}

pub fn holds(address: u64) -> bool {
    ARENA.holds(address)
        || IMAGE.holds(address)
        || BLOCKS.iter().chain(&THREAD).any(|area| area.holds(address))
}

pub fn stamp() -> u64 {
    STAMP ^ u64::from(unsafe { GetCurrentThreadId() })
}

pub fn region(address: u64) -> Option<MEMORY_BASIC_INFORMATION> {
    let mut found: MEMORY_BASIC_INFORMATION = unsafe { core::mem::zeroed() };
    let queried = unsafe {
        own_call(
            VirtualQuery as *const c_void,
            address,
            &raw mut found as u64,
            size_of::<MEMORY_BASIC_INFORMATION>() as u64,
            0,
            0,
        )
    };
    (queried != 0).then_some(found)
}

pub fn is_heap(found: &MEMORY_BASIC_INFORMATION) -> bool {
    found.State == MEM_COMMIT && found.Type == MEM_PRIVATE && found.Protect == PAGE_READWRITE
}

pub fn thread() {
    let marker = 0u8;
    let block: u64;
    unsafe {
        core::arch::asm!(
            "mov {}, gs:[0x30]",
            out(reg) block,
            options(nostack, readonly, preserves_flags)
        );
    }
    THREAD[0].set(allocation(&raw const marker as u64));
    THREAD[1].set(allocation(block));
    let stamp = stamp();
    let mut top = [0u64; TOP / 8];
    let mut address = HEAPS.start;
    while let Some(found) = region(address).filter(|_| address < HEAPS.end) {
        let base = found.BaseAddress as u64;
        address = base + found.RegionSize as u64;
        if !is_heap(&found) || holds(base) {
            continue;
        }
        let len = found.RegionSize.min(TOP);
        let mut read = 0usize;
        unsafe {
            own_call(
                ReadProcessMemory as *const c_void,
                GetCurrentProcess() as u64,
                address - len as u64,
                top.as_mut_ptr() as u64,
                len as u64,
                &raw mut read as u64,
            )
        };
        if top[..read / 8]
            .iter()
            .filter(|&&word| word == stamp)
            .count()
            >= SAVED
        {
            THREAD[2].set(base..address);
            return;
        }
    }
}

fn allocation(inside: u64) -> Range<u64> {
    let Some(start) = region(inside).map(|found| found.AllocationBase as u64) else {
        return 0..0;
    };
    let mut end = start;
    while let Some(found) = region(end).filter(|found| found.AllocationBase as u64 == start) {
        end = found.BaseAddress as u64 + found.RegionSize as u64;
    }
    start..end
}
