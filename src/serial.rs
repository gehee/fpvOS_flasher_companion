//! The serial port fpvOS recovery's updater answers on (USB CDC ACM, 1d6b:0104):
//! found, opened raw, read with a timeout. No external crates: termios through
//! libc on macOS (and Linux, for the tests), the Win32 COM API on Windows.

/// What the install talks through: a real port, or a test double.
pub trait Port: Send {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), String>;
    /// What is there, or what arrives within `ms`; 0 when nothing did.
    fn read(&mut self, buf: &mut [u8], ms: u32) -> Result<usize, String>;
}

/// The ports that may be the recovery's, by name. FPVOS_INSTALL_PORT names one
/// directly. The install asks each who it is before using it.
pub fn candidates() -> Vec<String> {
    if let Ok(p) = std::env::var("FPVOS_INSTALL_PORT") {
        return vec![p];
    }
    #[cfg(target_os = "windows")]
    {
        crate::win::com_ports(&["VID_1D6B&PID_0104"])
    }
    #[cfg(not(target_os = "windows"))]
    {
        // macOS names a CDC ACM port after the USB device (cu.usbmodem…);
        // Linux calls it ttyACM…
        let mut out: Vec<String> = std::fs::read_dir("/dev")
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| n.starts_with("cu.usbmodem") || n.starts_with("ttyACM"))
                    .map(|n| format!("/dev/{n}"))
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }
}

/// Whether the port is still there (it goes when the unit restarts).
pub fn present(name: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        crate::win::com_ports(&["VID_1D6B&PID_0104"]).iter().any(|p| p == name)
            || std::env::var("FPVOS_INSTALL_PORT").map(|p| p == name).unwrap_or(false)
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::path::Path::new(name).exists()
    }
}

/// In an open's error when another program holds the port (a browser tab of
/// the fpvOS flasher, most often): the install waits on it rather than
/// treating the unit as silent.
pub const BUSY: &str = "is in use by another program";

/// The error for a port someone else holds, the same on every OS.
pub fn busy_error(name: &str) -> String {
    format!("{name} {BUSY}: close any other program or browser tab using it.")
}

pub fn open(name: &str) -> Result<Box<dyn Port>, String> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(WinPort(crate::win::ComPort::open(name)?)))
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(Box::new(unix::UnixPort::open(name)?))
    }
}

#[cfg(target_os = "windows")]
struct WinPort(crate::win::ComPort);

#[cfg(target_os = "windows")]
impl Port for WinPort {
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.0.write_all(bytes)
    }
    fn read(&mut self, buf: &mut [u8], ms: u32) -> Result<usize, String> {
        self.0.read(buf, ms)
    }
}

#[cfg(not(target_os = "windows"))]
mod unix {
    use super::Port;
    use std::fs::{File, OpenOptions};
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    #[cfg(target_os = "macos")]
    const O_NOCTTY: i32 = 0x20000;
    #[cfg(target_os = "macos")]
    const O_NONBLOCK: i32 = 0x4;
    #[cfg(not(target_os = "macos"))]
    const O_NOCTTY: i32 = 0o400;
    #[cfg(not(target_os = "macos"))]
    const O_NONBLOCK: i32 = 0o4000;
    const POLLIN: i16 = 0x1;
    const POLLOUT: i16 = 0x4;
    const TCSANOW: i32 = 0;

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    extern "C" {
        // struct termios is passed as an opaque buffer: larger than it is on
        // macOS (72 bytes) or Linux (60), and only libc reads or writes it.
        fn tcgetattr(fd: i32, termios: *mut u8) -> i32;
        fn tcsetattr(fd: i32, action: i32, termios: *const u8) -> i32;
        fn cfmakeraw(termios: *mut u8);
        fn poll(fds: *mut PollFd, n: u32, timeout: i32) -> i32;
    }

    pub struct UnixPort {
        file: File,
        name: String,
    }

    impl UnixPort {
        pub fn open(name: &str) -> Result<UnixPort, String> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(O_NOCTTY | O_NONBLOCK)
                .open(name)
                .map_err(|e| match e.raw_os_error() {
                    // EBUSY: macOS and Linux refuse a second open of a tty in exclusive use
                    Some(16) => super::busy_error(name),
                    _ => format!("Could not open {name}: {e}. Close any other program or browser tab using it."),
                })?;
            let fd = file.as_raw_fd();
            let mut t = [0u8; 256];
            unsafe {
                // A pseudo-terminal in the tests, a CDC ACM port on a unit:
                // raw either way, so no byte is translated or swallowed.
                if tcgetattr(fd, t.as_mut_ptr()) == 0 {
                    cfmakeraw(t.as_mut_ptr());
                    tcsetattr(fd, TCSANOW, t.as_ptr());
                }
            }
            Ok(UnixPort { file, name: name.to_string() })
        }

        fn wait(&self, events: i16, ms: i32) -> Result<bool, String> {
            let mut p = PollFd { fd: self.file.as_raw_fd(), events, revents: 0 };
            let n = unsafe { poll(&mut p, 1, ms) };
            if n < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() == ErrorKind::Interrupted {
                    return Ok(false);
                }
                return Err(format!("{} went away: {e}", self.name));
            }
            Ok(n > 0)
        }
    }

    impl Port for UnixPort {
        fn write_all(&mut self, bytes: &[u8]) -> Result<(), String> {
            let mut off = 0;
            while off < bytes.len() {
                match self.file.write(&bytes[off..]) {
                    Ok(0) => return Err(format!("{} went away.", self.name)),
                    Ok(n) => off += n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                        if !self.wait(POLLOUT, 10_000)? {
                            return Err(format!("{} stopped taking data.", self.name));
                        }
                    }
                    Err(e) => return Err(format!("Writing to {} failed: {e}", self.name)),
                }
            }
            Ok(())
        }

        fn read(&mut self, buf: &mut [u8], ms: u32) -> Result<usize, String> {
            if !self.wait(POLLIN, ms.min(i32::MAX as u32) as i32)? {
                return Ok(0);
            }
            match self.file.read(buf) {
                // readable but nothing to read: the device is gone
                Ok(0) => Err(format!("{} went away.", self.name)),
                Ok(n) => Ok(n),
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => Ok(0),
                Err(e) => Err(format!("{} went away: {e}", self.name)),
            }
        }
    }
}
