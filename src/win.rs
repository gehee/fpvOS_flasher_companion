//! Windows, natively: the present USB devices and their drivers (SetupAPI),
//! the stock unit's COM port and the reboot packet written to it, running the
//! driver helper elevated and opening a link (the shell). No PowerShell: a
//! hidden `powershell -ExecutionPolicy Bypass` every few seconds is exactly
//! what antivirus heuristics look for, and it was slow besides.

#![allow(non_snake_case, clippy::upper_case_acronyms)]

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr::{null, null_mut};

type HANDLE = *mut c_void;
type HDEVINFO = *mut c_void;
type HKEY = *mut c_void;
type BOOL = i32;

const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;
const DIGCF_PRESENT: u32 = 0x2;
const DIGCF_ALLCLASSES: u32 = 0x4;
const SPDRP_SERVICE: u32 = 0x4;
const SPDRP_COMPATIBLEIDS: u32 = 0x2;
const DICS_FLAG_GLOBAL: u32 = 0x1;
const DIREG_DEV: u32 = 0x1;
const DIREG_DRV: u32 = 0x2;
const SUOI_FORCEDELETE: u32 = 0x1;
const CM_LOCATE_DEVNODE_NORMAL: u32 = 0x0;
const CR_SUCCESS: u32 = 0x0;
const KEY_READ: u32 = 0x20019;
const REG_SZ: u32 = 1;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const OPEN_EXISTING: u32 = 3;
const SEE_MASK_NOCLOSEPROCESS: u32 = 0x40;
const SEE_MASK_NOASYNC: u32 = 0x100;
const SW_HIDE: i32 = 0;
const SW_SHOWNORMAL: i32 = 1;
const INFINITE: u32 = 0xFFFF_FFFF;
const ERROR_CANCELLED: u32 = 1223;
const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const ENABLE_PROCESSED_INPUT: u32 = 0x1;
const ENABLE_LINE_INPUT: u32 = 0x2;
const ENABLE_ECHO_INPUT: u32 = 0x4;

#[repr(C)]
struct GUID {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

// {4D36E978-E325-11CE-BFC1-08002BE10318}: serial and parallel ports.
const GUID_DEVCLASS_PORTS: GUID =
    GUID { data1: 0x4D36E978, data2: 0xE325, data3: 0x11CE, data4: [0xBF, 0xC1, 0x08, 0x00, 0x2B, 0xE1, 0x03, 0x18] };

#[repr(C)]
struct SP_DEVINFO_DATA {
    cbSize: u32,
    class_guid: GUID,
    dev_inst: u32,
    reserved: usize,
}

#[repr(C)]
struct SHELLEXECUTEINFOW {
    cbSize: u32,
    fMask: u32,
    hwnd: *mut c_void,
    lpVerb: *const u16,
    lpFile: *const u16,
    lpParameters: *const u16,
    lpDirectory: *const u16,
    nShow: i32,
    hInstApp: *mut c_void,
    lpIDList: *mut c_void,
    lpClass: *const u16,
    hkeyClass: HKEY,
    dwHotKey: u32,
    hIconOrMonitor: *mut c_void,
    hProcess: HANDLE,
}

#[link(name = "setupapi")]
extern "system" {
    fn SetupDiGetClassDevsW(class: *const GUID, enumerator: *const u16, parent: *mut c_void, flags: u32) -> HDEVINFO;
    fn SetupDiEnumDeviceInfo(set: HDEVINFO, index: u32, data: *mut SP_DEVINFO_DATA) -> BOOL;
    fn SetupDiGetDeviceInstanceIdW(set: HDEVINFO, data: *mut SP_DEVINFO_DATA, id: *mut u16, len: u32, need: *mut u32) -> BOOL;
    fn SetupDiGetDeviceRegistryPropertyW(
        set: HDEVINFO,
        data: *mut SP_DEVINFO_DATA,
        property: u32,
        kind: *mut u32,
        buf: *mut u8,
        len: u32,
        need: *mut u32,
    ) -> BOOL;
    fn SetupDiOpenDevRegKey(set: HDEVINFO, data: *mut SP_DEVINFO_DATA, scope: u32, profile: u32, kind: u32, access: u32) -> HKEY;
    fn SetupDiDestroyDeviceInfoList(set: HDEVINFO) -> BOOL;
    fn SetupUninstallOEMInfW(inf: *const u16, flags: u32, reserved: *mut c_void) -> BOOL;
}

#[link(name = "newdev")]
extern "system" {
    fn DiUninstallDevice(hwnd: *mut c_void, set: HDEVINFO, data: *mut SP_DEVINFO_DATA, flags: u32, reboot: *mut BOOL) -> BOOL;
}

#[link(name = "cfgmgr32")]
extern "system" {
    fn CM_Locate_DevNodeW(devnode: *mut u32, id: *const u16, flags: u32) -> u32;
    fn CM_Reenumerate_DevNode(devnode: u32, flags: u32) -> u32;
}

#[link(name = "advapi32")]
extern "system" {
    fn RegQueryValueExW(key: HKEY, name: *const u16, reserved: *mut u32, kind: *mut u32, data: *mut u8, len: *mut u32) -> i32;
    fn RegCloseKey(key: HKEY) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *mut c_void, disp: u32, flags: u32, tmpl: HANDLE) -> HANDLE;
    fn GetCommState(file: HANDLE, dcb: *mut u32) -> BOOL;
    fn BuildCommDCBW(def: *const u16, dcb: *mut u32) -> BOOL;
    fn SetCommState(file: HANDLE, dcb: *const u32) -> BOOL;
    fn WriteFile(file: HANDLE, buf: *const u8, len: u32, written: *mut u32, overlapped: *mut c_void) -> BOOL;
    fn ReadFile(file: HANDLE, buf: *mut u8, len: u32, read: *mut u32, overlapped: *mut c_void) -> BOOL;
    fn SetCommTimeouts(file: HANDLE, timeouts: *const COMMTIMEOUTS) -> BOOL;
    fn FlushFileBuffers(file: HANDLE) -> BOOL;
    fn CloseHandle(h: HANDLE) -> BOOL;
    fn WaitForSingleObject(h: HANDLE, ms: u32) -> u32;
    fn GetExitCodeProcess(h: HANDLE, code: *mut u32) -> BOOL;
    fn GetLastError() -> u32;
    fn GetConsoleMode(console: HANDLE, mode: *mut u32) -> BOOL;
    fn SetConsoleMode(console: HANDLE, mode: u32) -> BOOL;
    fn ReadConsoleW(console: HANDLE, buf: *mut u16, len: u32, read: *mut u32, control: *mut c_void) -> BOOL;
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteExW(info: *mut SHELLEXECUTEINFOW) -> BOOL;
    fn ShellExecuteW(hwnd: *mut c_void, op: *const u16, file: *const u16, params: *const u16, dir: *const u16, show: i32) -> *mut c_void;
}

fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// A present device: its instance id (upper case, e.g. `USB\VID_1D6B&PID_0100\…`)
/// the service (driver) bound to it, empty for none, and its compatible ids
/// (upper case, e.g. `USB\CLASS_06&SUBCLASS_01&PROT_01`).
pub struct Device {
    pub instance: String,
    pub service: String,
    pub compatible: Vec<String>,
}

/// The USB class of each interface (or interface group) of the composite
/// device `id` (e.g. "VID_1D6B&PID_0101"), from its child devices'
/// compatible ids; 0 for a child whose class cannot be read. Empty when it
/// has no children yet.
pub fn interface_classes(devices: &[Device], id: &str) -> Vec<u8> {
    let child = format!("{id}&MI_");
    devices
        .iter()
        .filter(|d| d.instance.contains(&child))
        .map(|d| {
            d.compatible
                .iter()
                .find_map(|c| c.split_once("CLASS_").and_then(|(_, rest)| u8::from_str_radix(rest.get(..2)?, 16).ok()))
                .unwrap_or(0)
        })
        .collect()
}

/// The RNDIS network function of the composite device `id` (e.g.
/// "VID_1D6B&PID_0101"): its interface number and the driver bound to it
/// (see `aio::rndis_child` for what counts as RNDIS).
pub fn rndis_function(devices: &[Device], id: &str) -> Option<(u8, String)> {
    devices.iter().find_map(|d| crate::aio::rndis_child(&d.instance, &d.compatible, &d.service, id).map(|mi| (mi, d.service.clone())))
}

/// A string value of a registry key.
fn reg_string(key: HKEY, name: &str) -> Option<String> {
    let name = wide(name);
    let mut buf = [0u16; 512];
    let mut len = (buf.len() * 2) as u32;
    let mut kind = 0u32;
    let ok = unsafe { RegQueryValueExW(key, name.as_ptr(), null_mut(), &mut kind, buf.as_mut_ptr() as *mut u8, &mut len) };
    (ok == 0 && kind == REG_SZ).then(|| from_wide(&buf))
}

/// Undo a WinUSB binding this app made: every present device whose instance
/// id contains `id` (e.g. "VID_1D6B&PID_0101&MI_") AND whose driver is named
/// exactly `driver_name` (the `--name` the helper was given, which Windows
/// keeps as the driver's description) is uninstalled, the driver package
/// behind it (an `oemNN.inf`) is deleted from the driver store, and the bus is
/// rescanned so Windows binds its own driver again. A device with any other
/// driver is left alone. Needs administrator rights. Returns how many devices
/// were reset.
pub fn unbind_winusb(id: &str, driver_name: &str) -> Result<usize, String> {
    let mut infs: Vec<String> = Vec::new();
    let mut reset = 0usize;
    let mut failed: Option<u32> = None;
    devices(None, |set, data, instance| {
        if !instance.contains(id) {
            return;
        }
        unsafe {
            let key = SetupDiOpenDevRegKey(set, data, DICS_FLAG_GLOBAL, 0, DIREG_DRV, KEY_READ);
            if key == INVALID_HANDLE_VALUE {
                return;
            }
            let desc = reg_string(key, "DriverDesc");
            let inf = reg_string(key, "InfPath");
            RegCloseKey(key);
            if desc.as_deref() != Some(driver_name) {
                return; // not ours
            }
            if let Some(inf) = inf {
                // Only a third-party package; never one of Windows' own.
                if inf.to_ascii_lowercase().starts_with("oem") && !infs.contains(&inf) {
                    infs.push(inf);
                }
            }
            if DiUninstallDevice(null_mut(), set, data, 0, null_mut()) != 0 {
                reset += 1;
            } else {
                failed = Some(GetLastError());
            }
        }
    });
    if let Some(e) = failed {
        return Err(format!("Could not uninstall the device (error {e})."));
    }
    for inf in &infs {
        let w = wide(inf);
        if unsafe { SetupUninstallOEMInfW(w.as_ptr(), SUOI_FORCEDELETE, null_mut()) } == 0 {
            return Err(format!("Could not remove the driver package {inf} (error {}).", unsafe { GetLastError() }));
        }
    }
    // Rescan from the root, as "Scan for hardware changes" does.
    unsafe {
        let mut root = 0u32;
        if CM_Locate_DevNodeW(&mut root, null(), CM_LOCATE_DEVNODE_NORMAL) == CR_SUCCESS {
            CM_Reenumerate_DevNode(root, 0);
        }
    }
    Ok(reset)
}

/// Read a line from the console with echo off (a password). Reads the console
/// itself (CONIN$), not the standard input a windowed program may lack.
pub fn read_password(prompt: &str) -> Result<String, String> {
    let name = wide("CONIN$");
    unsafe {
        let h = CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null_mut(),
            OPEN_EXISTING,
            0,
            null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            return Err("no console to ask for the password (set FPVOS_AIO_PASSWORD)".into());
        }
        let mut mode = 0u32;
        let have_mode = GetConsoleMode(h, &mut mode) != 0;
        if have_mode {
            SetConsoleMode(h, (mode & !ENABLE_ECHO_INPUT) | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT);
        }
        eprint!("{prompt}");
        let mut buf = [0u16; 512];
        let mut read = 0u32;
        let ok = ReadConsoleW(h, buf.as_mut_ptr(), buf.len() as u32, &mut read, null_mut()) != 0;
        if have_mode {
            SetConsoleMode(h, mode);
        }
        CloseHandle(h);
        eprintln!();
        if !ok {
            return Err(format!("could not read the password (error {})", GetLastError()));
        }
        let text = String::from_utf16_lossy(&buf[..read as usize]);
        Ok(text.trim_end_matches(['\r', '\n']).to_string())
    }
}

/// The present devices of one setup class, or (no class) everything the USB
/// enumerator reports.
fn devices(class: Option<&GUID>, mut each: impl FnMut(HDEVINFO, &mut SP_DEVINFO_DATA, String)) {
    let usb = wide("USB");
    let (guid, enumerator, flags) = match class {
        Some(g) => (g as *const GUID, null(), DIGCF_PRESENT),
        None => (null(), usb.as_ptr(), DIGCF_PRESENT | DIGCF_ALLCLASSES),
    };
    unsafe {
        let set = SetupDiGetClassDevsW(guid, enumerator, null_mut(), flags);
        if set == INVALID_HANDLE_VALUE {
            return;
        }
        let mut i = 0;
        loop {
            let mut data: SP_DEVINFO_DATA = std::mem::zeroed();
            data.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
            if SetupDiEnumDeviceInfo(set, i, &mut data) == 0 {
                break;
            }
            i += 1;
            let mut id = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(set, &mut data, id.as_mut_ptr(), id.len() as u32, null_mut()) != 0 {
                each(set, &mut data, from_wide(&id).to_uppercase());
            }
        }
        SetupDiDestroyDeviceInfoList(set);
    }
}

/// Every present device on the USB bus, with its driver.
pub fn usb_devices() -> Vec<Device> {
    let mut out = Vec::new();
    devices(None, |set, data, instance| {
        let mut buf = [0u16; 256];
        let ok = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                set,
                data,
                SPDRP_SERVICE,
                null_mut(),
                buf.as_mut_ptr() as *mut u8,
                (buf.len() * 2) as u32,
                null_mut(),
            )
        };
        let service = if ok != 0 { from_wide(&buf) } else { String::new() };
        // REG_MULTI_SZ: strings one after another, an empty one ends the list.
        let mut ids = [0u16; 1024];
        let ok = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                set,
                data,
                SPDRP_COMPATIBLEIDS,
                null_mut(),
                ids.as_mut_ptr() as *mut u8,
                (ids.len() * 2) as u32,
                null_mut(),
            )
        };
        let compatible = if ok != 0 {
            ids.split(|&c| c == 0).take_while(|s| !s.is_empty()).map(|s| String::from_utf16_lossy(s).to_uppercase()).collect()
        } else {
            Vec::new()
        };
        out.push(Device { instance, service, compatible });
    });
    out
}

/// The COM port name (e.g. "COM5") of the first present port whose instance id
/// contains one of `ids` (e.g. "VID_1D6B&PID_0210").
pub fn com_port(ids: &[&str]) -> Option<String> {
    let mut found = None;
    devices(Some(&GUID_DEVCLASS_PORTS), |set, data, instance| {
        if found.is_some() || !ids.iter().any(|id| instance.contains(id)) {
            return;
        }
        unsafe {
            let key = SetupDiOpenDevRegKey(set, data, DICS_FLAG_GLOBAL, 0, DIREG_DEV, KEY_READ);
            if key == INVALID_HANDLE_VALUE {
                return;
            }
            let name = wide("PortName");
            let mut buf = [0u16; 64];
            let mut len = (buf.len() * 2) as u32;
            let mut kind = 0u32;
            if RegQueryValueExW(key, name.as_ptr(), null_mut(), &mut kind, buf.as_mut_ptr() as *mut u8, &mut len) == 0
                && kind == REG_SZ
            {
                found = Some(from_wide(&buf));
            }
            RegCloseKey(key);
        }
    });
    found
}

/// Every present COM port whose instance id contains one of `ids`.
pub fn com_ports(ids: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    devices(Some(&GUID_DEVCLASS_PORTS), |set, data, instance| {
        if !ids.iter().any(|id| instance.contains(id)) {
            return;
        }
        unsafe {
            let key = SetupDiOpenDevRegKey(set, data, DICS_FLAG_GLOBAL, 0, DIREG_DEV, KEY_READ);
            if key == INVALID_HANDLE_VALUE {
                return;
            }
            let name = wide("PortName");
            let mut buf = [0u16; 64];
            let mut len = (buf.len() * 2) as u32;
            let mut kind = 0u32;
            if RegQueryValueExW(key, name.as_ptr(), null_mut(), &mut kind, buf.as_mut_ptr() as *mut u8, &mut len) == 0
                && kind == REG_SZ
            {
                found.push(from_wide(&buf));
            }
            RegCloseKey(key);
        }
    });
    found
}

#[repr(C)]
struct COMMTIMEOUTS {
    read_interval: u32,
    read_multiplier: u32,
    read_constant: u32,
    write_multiplier: u32,
    write_constant: u32,
}

/// A COM port held open, read with a timeout (the fpvOS updater's serial link).
pub struct ComPort {
    h: HANDLE,
    name: String,
}

// The handle is only used from the thread that owns the port.
unsafe impl Send for ComPort {}

impl ComPort {
    pub fn open(name: &str) -> Result<ComPort, String> {
        let path = wide(format!(r"\\.\{name}"));
        unsafe {
            let h = CreateFileW(path.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, null_mut(), OPEN_EXISTING, 0, null_mut());
            if h == INVALID_HANDLE_VALUE {
                let e = GetLastError();
                // ERROR_ACCESS_DENIED: a COM port is opened by one program at a time
                if e == 5 {
                    return Err(crate::serial::busy_error(name));
                }
                return Err(format!("Could not open {name} (Windows error {e}): close any other program or browser tab using it."));
            }
            let mut dcb = [0u32; 7];
            dcb[0] = 28;
            let def = wide("baud=115200 parity=N data=8 stop=1");
            if GetCommState(h, dcb.as_mut_ptr()) == 0
                || BuildCommDCBW(def.as_ptr(), dcb.as_mut_ptr()) == 0
                || SetCommState(h, dcb.as_ptr()) == 0
            {
                let e = GetLastError();
                CloseHandle(h);
                return Err(format!("Could not configure {name} (Windows error {e})."));
            }
            Ok(ComPort { h, name: name.to_string() })
        }
    }

    /// Up to buf.len() bytes: what is there, or what arrives within `ms`.
    pub fn read(&mut self, buf: &mut [u8], ms: u32) -> Result<usize, String> {
        // MAXDWORD interval and multiplier: return as soon as anything is in,
        // else after the constant.
        let t = COMMTIMEOUTS {
            read_interval: u32::MAX,
            read_multiplier: u32::MAX,
            read_constant: ms.max(1),
            write_multiplier: 0,
            write_constant: 10_000,
        };
        unsafe {
            if SetCommTimeouts(self.h, &t) == 0 {
                return Err(format!("{} went away (Windows error {}).", self.name, GetLastError()));
            }
            let mut got = 0u32;
            if ReadFile(self.h, buf.as_mut_ptr(), buf.len() as u32, &mut got, null_mut()) == 0 {
                return Err(format!("{} went away (Windows error {}).", self.name, GetLastError()));
            }
            Ok(got as usize)
        }
    }

    pub fn write_all(&mut self, bytes: &[u8]) -> Result<(), String> {
        let mut off = 0;
        while off < bytes.len() {
            let mut written = 0u32;
            let ok = unsafe { WriteFile(self.h, bytes[off..].as_ptr(), (bytes.len() - off) as u32, &mut written, null_mut()) };
            if ok == 0 || written == 0 {
                return Err(format!("Writing to {} failed (Windows error {}).", self.name, unsafe { GetLastError() }));
            }
            off += written as usize;
        }
        Ok(())
    }
}

impl Drop for ComPort {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.h);
        }
    }
}

/// Write `bytes` to a COM port at 115200 8N1.
pub fn write_serial(port: &str, bytes: &[u8]) -> Result<(), String> {
    let path = wide(format!(r"\\.\{port}"));
    unsafe {
        let h = CreateFileW(path.as_ptr(), GENERIC_READ | GENERIC_WRITE, 0, null_mut(), OPEN_EXISTING, 0, null_mut());
        if h == INVALID_HANDLE_VALUE {
            return Err(format!("Could not open {port} (error {}). Close any other program using it.", GetLastError()));
        }
        // DCB is 28 bytes; its first field is its own length.
        let mut dcb = [0u32; 7];
        dcb[0] = 28;
        let def = wide("baud=115200 parity=N data=8 stop=1");
        let configured = GetCommState(h, dcb.as_mut_ptr()) != 0
            && BuildCommDCBW(def.as_ptr(), dcb.as_mut_ptr()) != 0
            && SetCommState(h, dcb.as_ptr()) != 0;
        if !configured {
            let e = GetLastError();
            CloseHandle(h);
            return Err(format!("Could not configure {port} (error {e})."));
        }
        // At most 3 s for the unit to take the bytes: a unit whose stock
        // firmware never reads this port (the P1 AIO) would hold them forever.
        let t = COMMTIMEOUTS { read_interval: 0, read_multiplier: 0, read_constant: 0, write_multiplier: 0, write_constant: 3000 };
        SetCommTimeouts(h, &t);
        let mut written = 0u32;
        let ok = WriteFile(h, bytes.as_ptr(), bytes.len() as u32, &mut written, null_mut()) != 0;
        if !ok || (written as usize) < bytes.len() {
            CloseHandle(h);
            return Err(format!("The unit did not take the command on {port} within 3 s."));
        }
        FlushFileBuffers(h);
        std::thread::sleep(std::time::Duration::from_millis(150));
        CloseHandle(h);
        if ok && written as usize == bytes.len() {
            Ok(())
        } else {
            Err(format!("Could not write to {port}."))
        }
    }
}

/// How an elevated run ended.
pub enum Elevated {
    Exited(u32),
    Declined,
    Failed(u32),
}

/// Run `exe` with `args` as administrator (the UAC prompt) and wait for it.
pub fn run_elevated(exe: &Path, args: &str) -> Elevated {
    let verb = wide("runas");
    let file = wide(exe.as_os_str());
    let params = wide(args);
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = SW_HIDE;
        if ShellExecuteExW(&mut info) == 0 {
            let e = GetLastError();
            return if e == ERROR_CANCELLED { Elevated::Declined } else { Elevated::Failed(e) };
        }
        if info.hProcess.is_null() {
            return Elevated::Failed(0);
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1u32;
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        Elevated::Exited(code)
    }
}

/// Open a URL in the default browser.
pub fn open_url(url: &str) {
    let op = wide("open");
    let target = wide(url);
    unsafe {
        ShellExecuteW(null_mut(), op.as_ptr(), target.as_ptr(), null(), null(), SW_SHOWNORMAL);
    }
}
