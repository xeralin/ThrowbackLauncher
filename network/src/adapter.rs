use std::io;

use crate::packet::Mac;

pub trait Adapter: Send + Sync {
    fn hardware(&self) -> Mac;
    fn read(&self, frame: &mut [u8]) -> io::Result<usize>;
    fn write(&self, frame: &[u8]) -> io::Result<()>;
}

#[cfg(target_os = "linux")]
pub use linux::Tap;
#[cfg(windows)]
pub use windows::Tap;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::mem;
    use std::os::fd::AsRawFd;

    use super::Adapter;
    use crate::packet::Mac;

    const DEVICE: &str = "/dev/net/tun";
    const READ_POLL_MS: i32 = 100;

    pub struct Tap {
        device: File,
        hardware: Mac,
    }

    impl Tap {
        pub fn open(name: &str) -> io::Result<Self> {
            let device = OpenOptions::new().read(true).write(true).open(DEVICE)?;
            let mut request: libc::ifreq = unsafe { mem::zeroed() };
            if name.len() >= request.ifr_name.len() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            for (slot, byte) in request.ifr_name.iter_mut().zip(name.bytes()) {
                *slot = byte as libc::c_char;
            }
            request.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short;
            let descriptor = device.as_raw_fd();
            if unsafe { libc::ioctl(descriptor, libc::TUNSETIFF, &mut request) } == -1 {
                return Err(io::Error::last_os_error());
            }
            if unsafe { libc::ioctl(descriptor, libc::SIOCGIFHWADDR, &mut request) } == -1 {
                return Err(io::Error::last_os_error());
            }
            let address = unsafe { request.ifr_ifru.ifru_hwaddr.sa_data };
            let mut hardware = Mac::default();
            for (byte, raw) in hardware.iter_mut().zip(address) {
                *byte = raw as u8;
            }
            Ok(Self { device, hardware })
        }
    }

    impl Adapter for Tap {
        fn hardware(&self) -> Mac {
            self.hardware
        }

        fn read(&self, frame: &mut [u8]) -> io::Result<usize> {
            let mut ready = libc::pollfd {
                fd: self.device.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let quiet = |error: io::Error| match error.kind() {
                io::ErrorKind::Interrupted => Ok(0),
                _ => Err(error),
            };
            match unsafe { libc::poll(&mut ready, 1, READ_POLL_MS) } {
                -1 => quiet(io::Error::last_os_error()),
                0 => Ok(0),
                _ => (&self.device).read(frame).or_else(quiet),
            }
        }

        fn write(&self, frame: &[u8]) -> io::Result<()> {
            (&self.device).write_all(frame)
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::cell::{Cell, UnsafeCell};
    use std::io;
    use std::mem;
    use std::net::Ipv4Addr;
    use std::os::windows::io::{AsRawHandle, HandleOrInvalid, HandleOrNull, OwnedHandle};
    use std::ptr;
    use std::sync::{Mutex, PoisonError};
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{
        ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, GENERIC_READ, GENERIC_WRITE, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile,
        WriteFile,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    use super::Adapter;
    use crate::packet::{HOSTS, Mac};

    const GET_MAC: u32 = control_code(1);
    const SET_MEDIA_STATUS: u32 = control_code(6);
    const CONFIG_DHCP_MASQ: u32 = control_code(7);
    const LEASE_SECONDS: u32 = 31_536_000;
    const READ_POLL_MS: u32 = 100;
    const PAUSE_LIMIT: u32 = 50;
    const DRAIN_MS: u32 = 500;
    const WRITERS: usize = 32;
    const ROOM: usize = 2048;

    const fn control_code(function: u32) -> u32 {
        0x22 << 16 | function << 2
    }

    struct Transfer {
        event: OwnedHandle,
        state: UnsafeCell<OVERLAPPED>,
        room: UnsafeCell<[u8; ROOM]>,
        pending: Cell<bool>,
    }

    unsafe impl Send for Transfer {}

    struct Reader {
        transfer: Transfer,
        pauses: Cell<u32>,
    }

    pub struct Tap {
        device: OwnedHandle,
        hardware: Mac,
        reader: Mutex<Option<Box<Reader>>>,
        writers: Mutex<Vec<Transfer>>,
    }

    fn event() -> io::Result<OwnedHandle> {
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        OwnedHandle::try_from(unsafe { HandleOrNull::from_raw_handle(event) })
            .map_err(|_| io::Error::last_os_error())
    }

    fn overlapped(event: &OwnedHandle) -> OVERLAPPED {
        OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        }
    }

    fn transfer() -> io::Result<Transfer> {
        let event = event()?;
        Ok(Transfer {
            state: UnsafeCell::new(overlapped(&event)),
            event,
            room: UnsafeCell::new([0; ROOM]),
            pending: Cell::new(false),
        })
    }

    fn started(outcome: i32) -> io::Result<()> {
        let error = io::Error::last_os_error();
        match outcome != 0 || error.raw_os_error() == Some(ERROR_IO_PENDING as i32) {
            true => Ok(()),
            false => Err(error),
        }
    }

    fn settled(transfer: &Transfer, wait: u32) -> bool {
        let event = transfer.event.as_raw_handle();
        !transfer.pending.get() || unsafe { WaitForSingleObject(event, wait) } == WAIT_OBJECT_0
    }

    fn control(device: &OwnedHandle, code: u32, buffer: &mut [u8]) -> io::Result<()> {
        let event = event()?;
        let state = UnsafeCell::new(overlapped(&event));
        let device = device.as_raw_handle();
        let (size, mut moved) = (buffer.len() as u32, 0);
        let room = buffer.as_mut_ptr().cast();
        let sent = unsafe {
            DeviceIoControl(
                device,
                code,
                room,
                size,
                room,
                size,
                &mut moved,
                state.get(),
            )
        };
        started(sent)?;
        match unsafe { GetOverlappedResult(device, state.get(), &mut moved, 1) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    fn lease(address: Ipv4Addr) -> [u8; 16] {
        let server = Ipv4Addr::from(u32::from(address) & !HOSTS);
        let mut lease = [0; 16];
        lease[..4].copy_from_slice(&address.octets());
        lease[4..8].copy_from_slice(&Ipv4Addr::from(!HOSTS).octets());
        lease[8..12].copy_from_slice(&server.octets());
        lease[12..].copy_from_slice(&LEASE_SECONDS.to_ne_bytes());
        lease
    }

    impl Tap {
        pub fn open(instance: &str, address: Ipv4Addr) -> io::Result<Self> {
            let path: Vec<u16> = format!(r"\\.\Global\{instance}.tap")
                .encode_utf16()
                .chain([0])
                .collect();
            let device = unsafe {
                HandleOrInvalid::from_raw_handle(CreateFileW(
                    path.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_SYSTEM | FILE_FLAG_OVERLAPPED,
                    ptr::null_mut(),
                ))
            };
            let device = OwnedHandle::try_from(device).map_err(|_| io::Error::last_os_error())?;
            let reader = Reader {
                transfer: transfer()?,
                pauses: Cell::new(0),
            };
            let writers: io::Result<Vec<Transfer>> = (0..WRITERS).map(|_| transfer()).collect();
            let writers = writers?;
            let mut hardware = Mac::default();
            control(&device, GET_MAC, &mut hardware)?;
            control(&device, CONFIG_DHCP_MASQ, &mut lease(address))?;
            control(&device, SET_MEDIA_STATUS, &mut 1u32.to_ne_bytes())?;
            Ok(Self {
                device,
                hardware,
                reader: Mutex::new(Some(Box::new(reader))),
                writers: Mutex::new(writers),
            })
        }

        fn receive(&self, transfer: &Transfer) -> io::Result<usize> {
            let device = self.device.as_raw_handle();
            if !transfer.pending.get() {
                let room = transfer.room.get().cast();
                let asked = unsafe {
                    ReadFile(
                        device,
                        room,
                        ROOM as u32,
                        ptr::null_mut(),
                        transfer.state.get(),
                    )
                };
                started(asked)?;
                transfer.pending.set(true);
            }
            match unsafe { WaitForSingleObject(transfer.event.as_raw_handle(), READ_POLL_MS) } {
                WAIT_OBJECT_0 => {}
                WAIT_TIMEOUT => return Ok(0),
                _ => return Err(io::Error::last_os_error()),
            }
            transfer.pending.set(false);
            let mut length = 0;
            match unsafe { GetOverlappedResult(device, transfer.state.get(), &mut length, 0) } {
                0 => Err(io::Error::last_os_error()),
                _ => Ok(length as usize),
            }
        }
    }

    impl Adapter for Tap {
        fn hardware(&self) -> Mac {
            self.hardware
        }

        fn read(&self, frame: &mut [u8]) -> io::Result<usize> {
            let reader = self.reader.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(reader) = reader.as_ref() else {
                return Ok(0);
            };
            match self.receive(&reader.transfer) {
                Ok(length) => {
                    reader.pauses.set(0);
                    let length = length.min(frame.len());
                    if length > 0 {
                        let room = unsafe { &*reader.transfer.room.get() };
                        frame[..length].copy_from_slice(&room[..length]);
                    }
                    Ok(length)
                }
                Err(error) => {
                    let paused = error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32);
                    reader.pauses.set(reader.pauses.get() + 1);
                    if !paused || reader.pauses.get() > PAUSE_LIMIT {
                        return Err(error);
                    }
                    thread::sleep(Duration::from_millis(READ_POLL_MS.into()));
                    Ok(0)
                }
            }
        }

        fn write(&self, frame: &[u8]) -> io::Result<()> {
            let writers = self.writers.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(writer) = writers.iter().find(|writer| settled(writer, 0)) else {
                return Ok(());
            };
            let length = frame.len().min(ROOM);
            let room = unsafe { &mut *writer.room.get() };
            room[..length].copy_from_slice(&frame[..length]);
            let sent = unsafe {
                WriteFile(
                    self.device.as_raw_handle(),
                    writer.room.get().cast(),
                    length as u32,
                    ptr::null_mut(),
                    writer.state.get(),
                )
            };
            let outcome = started(sent);
            writer.pending.set(sent == 0 && outcome.is_ok());
            outcome
        }
    }

    impl Drop for Tap {
        fn drop(&mut self) {
            let _ = control(&self.device, SET_MEDIA_STATUS, &mut 0u32.to_ne_bytes());
            unsafe { CancelIoEx(self.device.as_raw_handle(), ptr::null()) };
            let reader = self
                .reader
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            let writers = mem::take(
                self.writers
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner),
            );
            let mut pending = reader.iter().map(|reader| &reader.transfer).chain(&writers);
            if !pending.all(|transfer| settled(transfer, DRAIN_MS)) {
                mem::forget((reader, writers));
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_lease_names_address_mask_server_and_a_year() {
            let lease = lease(Ipv4Addr::new(10, 186, 12, 34));
            assert_eq!(lease[..4], [10, 186, 12, 34]);
            assert_eq!(lease[4..8], [255, 255, 0, 0]);
            assert_eq!(lease[8..12], [10, 186, 0, 0]);
            assert_eq!(lease[12..], [0x80, 0x33, 0xe1, 0x01]);
        }

        #[test]
        fn the_control_codes_match_the_driver_header() {
            assert_eq!(
                (GET_MAC, SET_MEDIA_STATUS, CONFIG_DHCP_MASQ),
                (0x22_0004, 0x22_0018, 0x22_001c)
            );
        }
    }
}

#[cfg(test)]
pub mod memory {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use super::Adapter;
    use crate::packet::Mac;

    const READ_POLL: Duration = Duration::from_millis(20);

    pub struct Memory {
        hardware: Mac,
        outgoing: Mutex<VecDeque<Vec<u8>>>,
        incoming: Mutex<Vec<Vec<u8>>>,
        arrived: Condvar,
    }

    impl Memory {
        pub fn new(hardware: Mac) -> Self {
            Self {
                hardware,
                outgoing: Mutex::default(),
                incoming: Mutex::default(),
                arrived: Condvar::new(),
            }
        }

        pub fn emit(&self, frame: Vec<u8>) {
            self.outgoing.lock().unwrap().push_back(frame);
        }

        pub fn take(&self, wait: Duration) -> Vec<Vec<u8>> {
            let frames = self.incoming.lock().unwrap();
            let empty = |frames: &mut Vec<Vec<u8>>| frames.is_empty();
            let (mut frames, _) = self
                .arrived
                .wait_timeout_while(frames, wait, empty)
                .unwrap();
            std::mem::take(&mut *frames)
        }
    }

    impl Adapter for Memory {
        fn hardware(&self) -> Mac {
            self.hardware
        }

        fn read(&self, frame: &mut [u8]) -> io::Result<usize> {
            let Some(next) = self.outgoing.lock().unwrap().pop_front() else {
                std::thread::sleep(READ_POLL);
                return Ok(0);
            };
            frame[..next.len()].copy_from_slice(&next);
            Ok(next.len())
        }

        fn write(&self, frame: &[u8]) -> io::Result<()> {
            self.incoming.lock().unwrap().push(frame.to_vec());
            self.arrived.notify_all();
            Ok(())
        }
    }
}
