#![windows_subsystem = "windows"]

use std::ffi::CStr;
use std::mem::{size_of, transmute, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::process::ExitCode;
use std::ptr::{null, null_mut};
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows_sys::core::{s, w, PCWSTR};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32First, Process32Next, PROCESSENTRY32, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, VirtualAllocEx, VirtualFreeEx, FILE_MAP_WRITE, MEM_COMMIT,
    MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows_sys::Win32::System::ProcessStatus::K32EnumProcessModules;
use windows_sys::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, OpenProcess, WaitForSingleObject, INFINITE,
    LPTHREAD_START_ROUTINE, PROCESS_CREATE_THREAD, PROCESS_QUERY_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};

static ENGINE_DLL: &[u8] = include_bytes!("../Liberator.dll");

const DLL_NAME: &str = "Liberator.dll";
const OPTIONS: PCWSTR = w!("LiberatorOptions");
const LOAD_TIMEOUT: Duration = Duration::from_secs(60);
const LOAD_POLL: Duration = Duration::from_millis(250);
const EXECUTABLES: [&[u8]; 4] = [
    b"RainbowSixGame.exe",
    b"RainbowSix.exe",
    b"RainbowSix_DX11.exe",
    b"RainbowSix_Vulkan.exe",
];

fn find_game() -> Option<u32> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut pe: PROCESSENTRY32 = unsafe { zeroed() };
    pe.dwSize = size_of::<PROCESSENTRY32>() as u32;
    let mut found = None;
    let mut more = unsafe { Process32First(snap, &mut pe) };
    while more != 0 {
        let exe = pe.szExeFile.map(|c| c as u8);
        let exe = CStr::from_bytes_until_nul(&exe).map_or(&[][..], CStr::to_bytes);
        if EXECUTABLES.iter().any(|n| exe.eq_ignore_ascii_case(n)) {
            found = Some(pe.th32ProcessID);
            break;
        }
        more = unsafe { Process32Next(snap, &mut pe) };
    }
    unsafe { CloseHandle(snap) };
    found
}

fn wide(path: &Path) -> Vec<u8> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn started(game: HANDLE) -> bool {
    let (mut module, mut needed) = (null_mut(), 0);
    let size = size_of::<HMODULE>() as u32;
    unsafe { K32EnumProcessModules(game, &mut module, size, &mut needed) != 0 }
}

fn load(pid: u32, dll: &Path) -> Option<HANDLE> {
    let handle = unsafe {
        OpenProcess(
            PROCESS_CREATE_THREAD
                | PROCESS_QUERY_INFORMATION
                | PROCESS_VM_OPERATION
                | PROCESS_VM_READ
                | PROCESS_VM_WRITE
                | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return None;
    }
    if !started(handle) {
        unsafe { CloseHandle(handle) };
        return None;
    }
    let path = wide(dll);
    let mut module = 0;
    unsafe {
        let commit = MEM_COMMIT | MEM_RESERVE;
        let remote = VirtualAllocEx(handle, null(), path.len(), commit, PAGE_READWRITE);
        if WriteProcessMemory(handle, remote, path.as_ptr().cast(), path.len(), null_mut()) != 0 {
            let kernel = GetModuleHandleA(s!("kernel32.dll"));
            let start: LPTHREAD_START_ROUTINE =
                transmute(GetProcAddress(kernel, s!("LoadLibraryW")));
            let thread = CreateRemoteThread(handle, null(), 0, start, remote, 0, null_mut());
            WaitForSingleObject(thread, INFINITE);
            GetExitCodeThread(thread, &mut module);
            CloseHandle(thread);
        }
        VirtualFreeEx(handle, remote, 0, MEM_RELEASE);
        if module == 0 {
            CloseHandle(handle);
            return None;
        }
    }
    Some(handle)
}

fn share(options: &str) {
    let memory = INVALID_HANDLE_VALUE;
    let size = options.len();
    unsafe {
        let section = CreateFileMappingW(memory, null(), PAGE_READWRITE, 0, 4096, OPTIONS);
        let view = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, size).Value;
        if !view.is_null() {
            options.as_ptr().copy_to(view.cast(), size);
        }
    }
}

fn place(dll: &Path) -> bool {
    if std::fs::read(dll).ok().as_deref() != Some(ENGINE_DLL) {
        let _ = std::fs::write(dll, ENGINE_DLL);
    }
    dll.is_file()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return ExitCode::from(2);
    }

    let Ok(exe) = std::env::current_exe() else {
        return ExitCode::FAILURE;
    };
    let dll = exe.with_file_name(DLL_NAME);
    if !place(&dll) {
        return ExitCode::FAILURE;
    }
    share(&(args.join(" ") + "\0"));

    let deadline = Instant::now() + LOAD_TIMEOUT;
    let game = loop {
        if let Some(handle) = find_game().and_then(|pid| load(pid, &dll)) {
            break handle;
        }
        if Instant::now() >= deadline {
            return ExitCode::FAILURE;
        }
        sleep(LOAD_POLL);
    };

    unsafe { WaitForSingleObject(game, INFINITE) };
    ExitCode::SUCCESS
}
