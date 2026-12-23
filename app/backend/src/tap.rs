use std::ffi::{OsStr, OsString};
use std::io::{self, Cursor};
use std::mem::ManuallyDrop;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fs, mem, ptr, thread};

use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use windows::Win32::Foundation::VARIANT_TRUE;
use windows::Win32::NetworkManagement::WindowsFirewall::{
    INetConnection, INetConnectionManager, INetFwPolicy2, INetFwRule, INetFwRules, NCME_DEFAULT,
    NET_FW_ACTION_ALLOW, NET_FW_IP_PROTOCOL_UDP, NET_FW_PROFILE2_ALL, NET_FW_PROFILE2_DOMAIN,
    NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_PUBLIC, NET_FW_RULE_DIR_IN, NcFreeNetconProperties,
    NetFwPolicy2, NetFwRule,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, CoCreateInstance, CoInitializeSecurity, EOAC_NONE,
    RPC_C_AUTHN_LEVEL_DEFAULT, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::Ole::{
    SafeArrayCreateVector, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
    SafeArrayPutElement,
};
use windows::Win32::System::Variant::{
    VARENUM, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_ARRAY, VT_BSTR, VT_VARIANT,
};
use windows::core::{BSTR, GUID, HSTRING};
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    DICD_GENERATE_ID, DIF_REGISTERDEVICE, DIF_REMOVE, DIGCF_PRESENT, DiInstallDevice,
    GUID_DEVCLASS_NET, HDEVINFO, SP_DEVINFO_DATA, SPDRP_DRIVER, SPDRP_HARDWAREID, SPOST_PATH,
    SetupCopyOEMInfW, SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList,
    SetupDiCreateDeviceInfoW, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiGetClassDevsW, SetupDiGetDeviceRegistryPropertyW, SetupDiSetDeviceRegistryPropertyW,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, GetLastError, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::env::{APP_NAME, DIR_NAME, Paths};
use crate::log;
use crate::multiplayer::SETUP_FAILED;
use crate::shortcut::Com;

const NAME: &str = "Throwback";
const COMPONENT: &str = "tap0901";
const HARDWARE_ID: &str = r"root\tap0901";
const ADAPTERS: &str =
    r"SYSTEM\CurrentControlSet\Control\Class\{4D36E972-E325-11CE-BFC1-08002BE10318}";
const CONNECTIONS: &str =
    r"SYSTEM\CurrentControlSet\Control\Network\{4D36E972-E325-11CE-BFC1-08002BE10318}";
const CONNECTION_MANAGER: GUID = GUID::from_u128(0xba126ad1_2166_11d1_b1d0_00805fc1270e);
const PACKAGE: &str =
    "https://github.com/OpenVPN/tap-windows6/releases/download/9.27.0/dist.win10.zip";
const PACKAGE_SHA256: &str = "36e2609b7ceefedcb978ce5c48caf9e0e5af83423717c4e2e3c1d7ebca8f62a5";
const DRIVER: [&str; 3] = ["OemVista.inf", "tap0901.cat", "tap0901.sys"];
const INSTALL_ADAPTER_ARG: &str = "--install-adapter";
const REMOVE_ADAPTER_ARG: &str = "--remove-adapter";
const APPEAR_CHECKS: u32 = 50;
const APPEAR_POLL: Duration = Duration::from_millis(200);

struct Tap {
    key: String,
    instance: String,
    name: String,
}

fn taps() -> Vec<Tap> {
    let Ok(adapters) = winreg::HKLM.open_subkey(ADAPTERS) else {
        return Vec::new();
    };
    let tap = |key: String| {
        let adapter = adapters.open_subkey(&key).ok()?;
        let driver: String = adapter.get_value("ComponentId").ok()?;
        let instance: String = adapter.get_value("NetCfgInstanceId").ok()?;
        let connection = format!(r"{CONNECTIONS}\{instance}\Connection");
        let name = winreg::HKLM
            .open_subkey(connection)
            .and_then(|connection| connection.get_value("Name"))
            .unwrap_or_default();
        driver.to_lowercase().ends_with(COMPONENT).then_some(Tap {
            key,
            instance,
            name,
        })
    };
    adapters
        .enum_keys()
        .map_while(Result::ok)
        .filter_map(tap)
        .collect()
}

fn ours() -> Option<Tap> {
    taps().into_iter().find(|tap| tap.name == NAME)
}

pub fn installed() -> Option<String> {
    ours().map(|tap| tap.instance)
}

pub fn install() -> Result<(), String> {
    match elevate(INSTALL_ADAPTER_ARG) {
        Ok(true) => Ok(()),
        Ok(false) => Err(SETUP_FAILED.to_owned()),
        Err(detail) => Err(log::fail(SETUP_FAILED, detail)),
    }
}

pub fn remove() {
    if ours().is_some() {
        let _ = elevate(REMOVE_ADAPTER_ARG);
    }
}

pub fn elevated(args: &[String]) -> Option<i32> {
    let done = match args.get(1).map(String::as_str) {
        Some(INSTALL_ADAPTER_ARG) => {
            log::init(Paths::detect().errors_file());
            let _com = Com::init();
            let _ = unsafe {
                CoInitializeSecurity(
                    None,
                    -1,
                    None,
                    None,
                    RPC_C_AUTHN_LEVEL_DEFAULT,
                    RPC_C_IMP_LEVEL_IMPERSONATE,
                    None,
                    EOAC_NONE,
                    None,
                )
            };
            set_up()
                .map_err(|detail| log::fail(SETUP_FAILED, detail))
                .is_ok()
        }
        Some(REMOVE_ADAPTER_ARG) => {
            let _com = Com::init();
            take_down().is_ok()
        }
        _ => return None,
    };
    Some(i32::from(!done))
}

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

fn failed(step: &str) -> String {
    format!("{step}: {}", io::Error::last_os_error())
}

fn elevate(arg: &str) -> Result<bool, String> {
    let program = env::current_exe().map_err(|error| error.to_string())?;
    let (program, verb, arg) = (wide(program), wide("runas"), wide(arg));
    let mut info = SHELLEXECUTEINFOW {
        cbSize: mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: verb.as_ptr(),
        lpFile: program.as_ptr(),
        lpParameters: arg.as_ptr(),
        nShow: SW_HIDE,
        ..Default::default()
    };
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        return Err(match unsafe { GetLastError() } {
            ERROR_CANCELLED => "authorization was declined".to_owned(),
            _ => failed("elevation"),
        });
    }
    let mut code = 1;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
    }
    Ok(code == 0)
}

fn set_up() -> Result<(), String> {
    if ours().is_none() {
        let folder = staging()?;
        let created = unpack(&folder).and_then(|()| create(&folder.join(DRIVER[0])));
        let _ = fs::remove_dir_all(&folder);
        created?;
    }
    let program = env::current_exe().map_err(|error| error.to_string())?;
    if let Err(error) = allow(&program) {
        log::fail("Firewall rules failed", error);
    }
    Ok(())
}

fn take_down() -> Result<(), String> {
    let _ = forbid();
    let Some(tap) = ours() else {
        return Ok(());
    };
    let devices = Devices(unsafe {
        SetupDiGetClassDevsW(
            &GUID_DEVCLASS_NET,
            ptr::null(),
            ptr::null_mut(),
            DIGCF_PRESENT,
        )
    });
    if !devices.valid() {
        return Err(failed("device list"));
    }
    let suffix = format!(r"\{}", tap.key);
    let mut data = Devices::entry();
    let mut index = 0;
    while unsafe { SetupDiEnumDeviceInfo(devices.0, index, &mut data) } != 0 {
        index += 1;
        if devices
            .driver(&data)
            .is_some_and(|driver| driver.ends_with(&suffix))
        {
            return match unsafe { SetupDiCallClassInstaller(DIF_REMOVE, devices.0, &data) } {
                0 => Err(failed("device removal")),
                _ => Ok(()),
            };
        }
    }
    Ok(())
}

fn staging() -> Result<PathBuf, String> {
    let mut windows = [0; 260];
    let length = unsafe { GetSystemWindowsDirectoryW(windows.as_mut_ptr(), windows.len() as u32) };
    let windows = windows.get(..length as usize).filter(|_| length > 0);
    let windows = windows.ok_or_else(|| failed("Windows folder"))?;
    let mut tag = [0; 8];
    SystemRandom::new()
        .fill(&mut tag)
        .map_err(|_| failed("random name"))?;
    let name = format!("{DIR_NAME}.tap.{:016x}", u64::from_ne_bytes(tag));
    let folder = PathBuf::from(OsString::from_wide(windows))
        .join("Temp")
        .join(name);
    fs::create_dir(&folder).map_err(|error| error.to_string())?;
    Ok(folder)
}

fn unpack(folder: &Path) -> Result<(), String> {
    let package = crate::github::bytes(PACKAGE).map_err(|error| format!("{error:#}"))?;
    let sum: String = digest(&SHA256, &package)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if sum != PACKAGE_SHA256 {
        return Err(format!("the driver package has the checksum {sum}"));
    }
    let mut archive =
        zip::ZipArchive::new(Cursor::new(package)).map_err(|error| error.to_string())?;
    for file in DRIVER {
        let name = format!("dist.win10/amd64/{file}");
        let mut entry = archive
            .by_name(&name)
            .map_err(|error| format!("{name}: {error}"))?;
        let target = fs::File::create_new(folder.join(file));
        let mut target = target.map_err(|error| error.to_string())?;
        io::copy(&mut entry, &mut target).map_err(|error| format!("{name}: {error}"))?;
    }
    Ok(())
}

fn create(inf: &Path) -> Result<(), String> {
    let known: Vec<String> = taps().into_iter().map(|tap| tap.instance).collect();
    let device = Device::register()?;
    let inf = wide(inf);
    let mut reboot = 0;
    let installed = unsafe {
        SetupCopyOEMInfW(
            inf.as_ptr(),
            ptr::null(),
            SPOST_PATH,
            0,
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
        ) != 0
            && DiInstallDevice(
                ptr::null_mut(),
                device.devices.0,
                &device.data,
                ptr::null(),
                0,
                &mut reboot,
            ) != 0
    };
    let named = match installed {
        false => Err(failed("driver installation")),
        true => appear(|| {
            taps()
                .into_iter()
                .find(|tap| !known.contains(&tap.instance))
        })
        .ok_or_else(|| "the adapter did not appear".to_owned())
        .and_then(|tap| rename(&tap.instance)),
    };
    if named.is_err() {
        device.remove();
    }
    named
}

fn appear<T>(mut find: impl FnMut() -> Option<T>) -> Option<T> {
    for _ in 0..APPEAR_CHECKS {
        if let Some(found) = find() {
            return Some(found);
        }
        thread::sleep(APPEAR_POLL);
    }
    None
}

fn rename(instance: &str) -> Result<(), String> {
    let id =
        GUID::try_from(instance.trim_matches(['{', '}'])).map_err(|error| error.to_string())?;
    let mut failure = None;
    let connection = appear(|| {
        connection(id)
            .map_err(|error| failure = Some(error))
            .ok()
            .flatten()
    })
    .ok_or_else(|| match failure {
        Some(error) => format!("connections: {error}"),
        None => "the connection did not appear".to_owned(),
    })?;
    unsafe { connection.Rename(&HSTRING::from(NAME)) }
        .map_err(|error| format!("rename: {error}"))?;
    appear(ours)
        .map(drop)
        .ok_or_else(|| "the new name did not show".to_owned())
}

fn connection(id: GUID) -> windows::core::Result<Option<INetConnection>> {
    let manager: INetConnectionManager =
        unsafe { CoCreateInstance(&CONNECTION_MANAGER, None, CLSCTX_ALL) }?;
    let connections = unsafe { manager.EnumConnections(NCME_DEFAULT) }?;
    loop {
        let (mut item, mut fetched) = ([None], 0);
        unsafe { connections.Next(&mut item, &mut fetched) }?;
        let Some(connection) = item[0].take() else {
            return Ok(None);
        };
        let properties = unsafe { connection.GetProperties() }?;
        let found = unsafe { (*properties).guidId } == id;
        unsafe { NcFreeNetconProperties(properties) };
        if found {
            return Ok(Some(connection));
        }
    }
}

fn forbid() -> windows::core::Result<()> {
    clear(&rules()?, &BSTR::from(APP_NAME))?;
    exclude(false)
}

fn policy() -> windows::core::Result<INetFwPolicy2> {
    unsafe { CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER) }
}

fn rules() -> windows::core::Result<INetFwRules> {
    unsafe { policy()?.Rules() }
}

fn clear(rules: &INetFwRules, name: &BSTR) -> windows::core::Result<()> {
    while unsafe { rules.Item(name) }.is_ok() {
        unsafe { rules.Remove(name) }?;
    }
    Ok(())
}

fn allow(program: &Path) -> windows::core::Result<()> {
    let (rules, name) = (rules()?, BSTR::from(APP_NAME));
    let rule: INetFwRule = unsafe { CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER) }?;
    unsafe {
        rule.SetName(&name)?;
        rule.SetGrouping(&name)?;
        rule.SetDirection(NET_FW_RULE_DIR_IN)?;
        rule.SetAction(NET_FW_ACTION_ALLOW)?;
        rule.SetProtocol(NET_FW_IP_PROTOCOL_UDP.0)?;
        rule.SetProfiles(NET_FW_PROFILE2_ALL.0)?;
        rule.SetEnabled(VARIANT_TRUE)?;
        rule.SetApplicationName(&BSTR::from(program.to_string_lossy().as_ref()))?;
    }
    clear(&rules, &name)?;
    unsafe { rules.Add(&rule) }?;
    exclude(true)
}

fn exclude(listed: bool) -> windows::core::Result<()> {
    let policy = policy()?;
    for profile in [
        NET_FW_PROFILE2_DOMAIN,
        NET_FW_PROFILE2_PRIVATE,
        NET_FW_PROFILE2_PUBLIC,
    ] {
        let current = unsafe { policy.get_ExcludedInterfaces(profile) }?;
        let mut names = items(&current)?;
        names.retain(|item| !named(item));
        if listed {
            names.push(VARIANT::from(BSTR::from(NAME)));
        }
        unsafe { policy.put_ExcludedInterfaces(profile, &array(&names)?) }?;
    }
    Ok(())
}

fn named(item: &VARIANT) -> bool {
    item.vt() == VT_BSTR
        && unsafe { item.Anonymous.Anonymous.Anonymous.bstrVal.to_string() } == NAME
}

fn items(list: &VARIANT) -> windows::core::Result<Vec<VARIANT>> {
    if list.vt() != VARENUM(VT_ARRAY.0 | VT_VARIANT.0) {
        return Ok(Vec::new());
    }
    unsafe {
        let array = list.Anonymous.Anonymous.Anonymous.parray;
        let (first, last) = (SafeArrayGetLBound(array, 1)?, SafeArrayGetUBound(array, 1)?);
        (first..=last)
            .map(|index| {
                let mut item = VARIANT::default();
                SafeArrayGetElement(array, &index, (&raw mut item).cast())?;
                Ok(item)
            })
            .collect()
    }
}

fn array(items: &[VARIANT]) -> windows::core::Result<VARIANT> {
    unsafe {
        let array = SafeArrayCreateVector(VT_VARIANT, 0, items.len() as u32);
        for (index, item) in (0..).zip(items) {
            SafeArrayPutElement(array, &index, (&raw const *item).cast())?;
        }
        let value = VARIANT_0_0 {
            vt: VARENUM(VT_ARRAY.0 | VT_VARIANT.0),
            wReserved1: 0,
            wReserved2: 0,
            wReserved3: 0,
            Anonymous: VARIANT_0_0_0 { parray: array },
        };
        Ok(VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(value),
            },
        })
    }
}

struct Devices(HDEVINFO);

impl Devices {
    fn valid(&self) -> bool {
        self.0 != INVALID_HANDLE_VALUE as HDEVINFO
    }

    fn entry() -> SP_DEVINFO_DATA {
        SP_DEVINFO_DATA {
            cbSize: mem::size_of::<SP_DEVINFO_DATA>() as u32,
            ..Default::default()
        }
    }

    fn driver(&self, data: &SP_DEVINFO_DATA) -> Option<String> {
        let mut text = [0u16; 128];
        let size = mem::size_of_val(&text) as u32;
        let read = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                self.0,
                data,
                SPDRP_DRIVER,
                ptr::null_mut(),
                text.as_mut_ptr().cast(),
                size,
                ptr::null_mut(),
            )
        };
        let end = text.iter().position(|&unit| unit == 0)?;
        (read != 0).then(|| String::from_utf16_lossy(&text[..end]))
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        if self.valid() {
            unsafe { SetupDiDestroyDeviceInfoList(self.0) };
        }
    }
}

struct Device {
    devices: Devices,
    data: SP_DEVINFO_DATA,
}

impl Device {
    fn register() -> Result<Self, String> {
        let devices =
            Devices(unsafe { SetupDiCreateDeviceInfoList(&GUID_DEVCLASS_NET, ptr::null_mut()) });
        if !devices.valid() {
            return Err(failed("device list"));
        }
        let mut data = Devices::entry();
        let (class, mut hardware) = (wide("Net"), wide(HARDWARE_ID));
        hardware.push(0);
        let registered = unsafe {
            SetupDiCreateDeviceInfoW(
                devices.0,
                class.as_ptr(),
                &GUID_DEVCLASS_NET,
                ptr::null(),
                ptr::null_mut(),
                DICD_GENERATE_ID,
                &mut data,
            ) != 0
                && SetupDiSetDeviceRegistryPropertyW(
                    devices.0,
                    &mut data,
                    SPDRP_HARDWAREID,
                    hardware.as_ptr().cast(),
                    mem::size_of_val(hardware.as_slice()) as u32,
                ) != 0
                && SetupDiCallClassInstaller(DIF_REGISTERDEVICE, devices.0, &data) != 0
        };
        match registered {
            true => Ok(Self { devices, data }),
            false => Err(failed("device registration")),
        }
    }

    fn remove(&self) {
        unsafe { SetupDiCallClassInstaller(DIF_REMOVE, self.devices.0, &self.data) };
    }
}
