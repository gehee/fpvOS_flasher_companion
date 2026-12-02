//! Userspace RNDIS host for the BETAFPV P1 AIO on stock firmware.
//!
//! The stock AIO exposes its USB network as an RNDIS gadget (`1d6b:0101`).
//! Windows and Linux have an in-box RNDIS host driver; macOS has none, so a
//! Mac gets no network interface and cannot SSH to the unit. Rather than ask
//! anyone to install a driver, the companion speaks RNDIS itself over libusb:
//! it claims the gadget's two interfaces (a control interface carrying RNDIS
//! control messages over EP0, and a data interface carrying Ethernet frames on
//! bulk endpoints), then a userspace TCP/IP stack (smoltcp, a later layer) and
//! an SSH client run the P1 AIO installer on stock.
//!
//! This file is the transport and the RNDIS protocol only:
//!   * message encode/decode and the data-path framing (platform-independent,
//!     unit-tested below),
//!   * a libusb-backed `RndisLink` that INITIALIZEs the gadget, learns its MAC
//!     and max transfer size, enables receiving, and then sends and receives
//!     raw Ethernet frames.
//!
//! What sits on top of it, in later layers:
//!   * `net`: smoltcp over this link (`net::FrameLink`), with the PC at
//!     192.168.3.50, handing the TCP connection out as a local socket;
//!   * an SSH client over that TCP socket to run `install.sh` on stock;
//!   * on Windows, libusb reaches the gadget through WinUSB, which `aio`
//!     binds to stock's RNDIS function first with the app's libwdi helper
//!     (one UAC prompt, once per PC) in place of Windows' RNDIS driver.
//!
//! RNDIS reference: Microsoft's "Remote NDIS" specification and USB CDC; the
//! same message set U-Boot and the Linux `rndis_host` driver implement.

#![allow(dead_code)]

use std::os::raw::{c_int, c_uchar, c_uint, c_void};

// ---- RNDIS protocol --------------------------------------------------------

// Message types. A completion is the request type with the top bit set.
pub const MSG_PACKET: u32 = 0x0000_0001;
pub const MSG_INITIALIZE: u32 = 0x0000_0002;
pub const MSG_HALT: u32 = 0x0000_0003;
pub const MSG_QUERY: u32 = 0x0000_0004;
pub const MSG_SET: u32 = 0x0000_0005;
pub const MSG_KEEPALIVE: u32 = 0x0000_0008;
pub const CMPLT: u32 = 0x8000_0000;

pub const STATUS_SUCCESS: u32 = 0x0000_0000;

// OIDs used here.
pub const OID_802_3_CURRENT_ADDRESS: u32 = 0x0101_0102;
pub const OID_GEN_MAXIMUM_FRAME_SIZE: u32 = 0x0001_0106;
pub const OID_GEN_CURRENT_PACKET_FILTER: u32 = 0x0001_010E;

// Packet-filter bits (OID_GEN_CURRENT_PACKET_FILTER): directed to us, all
// multicast, and broadcast is enough to receive ARP replies and our own TCP.
pub const PACKET_FILTER: u32 = 0x0000_0001 | 0x0000_0004 | 0x0000_0008;

// The RNDIS data header is 44 bytes; the Ethernet frame follows it. DataOffset
// is measured from the start of the DataOffset field (byte 8), so 36 => 44.
pub const PACKET_HEADER_LEN: usize = 44;
const DATA_OFFSET_FROM_FIELD: u32 = (PACKET_HEADER_LEN - 8) as u32;

// Our INITIALIZE asks for this ceiling on a single USB transfer; the device
// answers with its own, and we keep the smaller.
pub const HOST_MAX_TRANSFER: u32 = 0x4000;

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_le_bytes());
}
fn get_u32(buf: &[u8], off: usize) -> Option<u32> {
    buf.get(off..off + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// REMOTE_NDIS_INITIALIZE_MSG.
pub fn initialize_msg(request_id: u32) -> Vec<u8> {
    let mut m = Vec::with_capacity(24);
    put_u32(&mut m, MSG_INITIALIZE);
    put_u32(&mut m, 24); // MessageLength
    put_u32(&mut m, request_id);
    put_u32(&mut m, 1); // MajorVersion
    put_u32(&mut m, 0); // MinorVersion
    put_u32(&mut m, HOST_MAX_TRANSFER);
    m
}

/// REMOTE_NDIS_QUERY_MSG with no input buffer (the common case).
pub fn query_msg(request_id: u32, oid: u32) -> Vec<u8> {
    let mut m = Vec::with_capacity(28);
    put_u32(&mut m, MSG_QUERY);
    put_u32(&mut m, 28); // MessageLength
    put_u32(&mut m, request_id);
    put_u32(&mut m, oid);
    put_u32(&mut m, 0); // InformationBufferLength
    put_u32(&mut m, 0); // InformationBufferOffset
    put_u32(&mut m, 0); // Reserved (DeviceVcHandle)
    m
}

/// REMOTE_NDIS_SET_MSG carrying a 4-byte value (e.g. the packet filter).
pub fn set_u32_msg(request_id: u32, oid: u32, value: u32) -> Vec<u8> {
    let mut m = Vec::with_capacity(32);
    put_u32(&mut m, MSG_SET);
    put_u32(&mut m, 32); // MessageLength = 28 header + 4 data
    put_u32(&mut m, request_id);
    put_u32(&mut m, oid);
    put_u32(&mut m, 4); // InformationBufferLength
    put_u32(&mut m, 20); // InformationBufferOffset (from RequestId => data at byte 28)
    put_u32(&mut m, 0); // Reserved
    put_u32(&mut m, value);
    m
}

/// REMOTE_NDIS_KEEPALIVE_MSG.
pub fn keepalive_msg(request_id: u32) -> Vec<u8> {
    let mut m = Vec::with_capacity(16);
    put_u32(&mut m, MSG_KEEPALIVE);
    put_u32(&mut m, 16);
    put_u32(&mut m, request_id);
    m
}

/// REMOTE_NDIS_HALT_MSG (no completion is sent).
pub fn halt_msg(request_id: u32) -> Vec<u8> {
    let mut m = Vec::with_capacity(12);
    put_u32(&mut m, MSG_HALT);
    put_u32(&mut m, 12);
    put_u32(&mut m, request_id);
    m
}

/// A parsed control-message completion.
#[derive(Debug, Clone)]
pub struct Completion {
    pub msg_type: u32,
    pub request_id: u32,
    pub status: u32,
    /// For a QUERY completion, the returned information buffer.
    pub info: Vec<u8>,
    /// The whole completion, for the few fixed-layout fields (e.g. the device
    /// MaxTransferSize in an INITIALIZE completion) that `info` does not cover.
    pub raw: Vec<u8>,
}

impl Completion {
    /// Device MaxTransferSize from an INITIALIZE completion (offset 36).
    pub fn init_max_transfer(&self) -> Option<u32> {
        if self.msg_type == (MSG_INITIALIZE | CMPLT) {
            get_u32(&self.raw, 36)
        } else {
            None
        }
    }
}

/// Parse an INITIALIZE/QUERY/SET/KEEPALIVE completion. Returns None if the
/// buffer is too short or claims a length past its end.
pub fn parse_completion(buf: &[u8]) -> Option<Completion> {
    let msg_type = get_u32(buf, 0)?;
    let len = get_u32(buf, 4)? as usize;
    if len < 16 || len > buf.len() {
        return None;
    }
    let request_id = get_u32(buf, 8)?;
    let status = get_u32(buf, 12)?;
    let mut info = Vec::new();
    if msg_type == (MSG_QUERY | CMPLT) {
        // InformationBufferOffset is from the start of RequestId (byte 8).
        let ib_len = get_u32(buf, 16)? as usize;
        let ib_off = get_u32(buf, 20)? as usize;
        let start = 8 + ib_off;
        if ib_len > 0 {
            let end = start.checked_add(ib_len)?;
            if end <= len {
                info = buf[start..end].to_vec();
            }
        }
    }
    Some(Completion { msg_type, request_id, status, info, raw: buf[..len].to_vec() })
}

/// Wrap one Ethernet frame in a REMOTE_NDIS_PACKET_MSG.
pub fn wrap_packet(frame: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(PACKET_HEADER_LEN + frame.len());
    put_u32(&mut m, MSG_PACKET);
    put_u32(&mut m, (PACKET_HEADER_LEN + frame.len()) as u32); // MessageLength
    put_u32(&mut m, DATA_OFFSET_FROM_FIELD); // DataOffset
    put_u32(&mut m, frame.len() as u32); // DataLength
    for _ in 0..7 {
        put_u32(&mut m, 0); // OOB * 3, PerPacketInfo * 2, VcHandle, Reserved
    }
    debug_assert_eq!(m.len(), PACKET_HEADER_LEN);
    m.extend_from_slice(frame);
    m
}

/// The bulk-OUT transfer for one frame. A transfer whose length is a whole
/// number of USB packets ends only with a short packet, which a plain bulk
/// write does not send, and the gadget would wait for more. Linux's
/// `rndis_host` appends one byte then, outside MessageLength, which the gadget
/// ignores; so does this. (64 divides both full-speed and high-speed packet
/// sizes, so testing it covers either.)
pub fn bulk_out_payload(frame: &[u8]) -> Vec<u8> {
    let mut m = wrap_packet(frame);
    if m.len() % 64 == 0 {
        m.push(0);
    }
    m
}

/// Unwrap every REMOTE_NDIS_PACKET_MSG in a received bulk buffer. A single
/// bulk transfer may carry several frames back to back; a malformed or
/// truncated record ends the scan rather than erroring (device quirk headroom).
pub fn unwrap_packets(buf: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos + 8 <= buf.len() {
        let msg_type = match get_u32(buf, pos) {
            Some(v) => v,
            None => break,
        };
        let msg_len = match get_u32(buf, pos + 4) {
            Some(v) => v as usize,
            None => break,
        };
        if msg_type != MSG_PACKET || msg_len < PACKET_HEADER_LEN || pos + msg_len > buf.len() {
            break;
        }
        let data_off = match get_u32(buf, pos + 8) {
            Some(v) => v as usize,
            None => break,
        };
        let data_len = match get_u32(buf, pos + 12) {
            Some(v) => v as usize,
            None => break,
        };
        let start = pos + 8 + data_off;
        let end = match start.checked_add(data_len) {
            Some(e) => e,
            None => break,
        };
        if end <= pos + msg_len && end <= buf.len() {
            out.push(buf[start..end].to_vec());
        }
        pos += msg_len;
    }
    out
}

// ---- libusb transport ------------------------------------------------------
//
// Reuses the libusb the rest of the app links (see build.rs). On Windows the
// gadget's RNDIS function must be bound to WinUSB first (see `aio`).

const SEND_ENCAPSULATED_COMMAND: u8 = 0x00;
const GET_ENCAPSULATED_RESPONSE: u8 = 0x01;
const CTRL_OUT: u8 = 0x21; // host->device, class, interface
const CTRL_IN: u8 = 0xA1; // device->host, class, interface

extern "C" {
    fn libusb_init(ctx: *mut *mut c_void) -> c_int;
    fn libusb_exit(ctx: *mut c_void);
    fn libusb_open_device_with_vid_pid(ctx: *mut c_void, vid: u16, pid: u16) -> *mut c_void;
    fn libusb_close(h: *mut c_void);
    fn libusb_get_device(h: *mut c_void) -> *mut c_void;
    fn libusb_detach_kernel_driver(h: *mut c_void, iface: c_int) -> c_int;
    fn libusb_claim_interface(h: *mut c_void, iface: c_int) -> c_int;
    fn libusb_release_interface(h: *mut c_void, iface: c_int) -> c_int;
    fn libusb_control_transfer(
        h: *mut c_void,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: *mut c_uchar,
        length: u16,
        timeout: c_uint,
    ) -> c_int;
    fn libusb_bulk_transfer(
        h: *mut c_void,
        endpoint: c_uchar,
        data: *mut c_uchar,
        length: c_int,
        transferred: *mut c_int,
        timeout: c_uint,
    ) -> c_int;
}

/// Which interfaces and endpoints carry the RNDIS function.
#[derive(Debug, Clone, Copy)]
pub struct RndisInterfaces {
    pub control_iface: u8,
    pub data_iface: u8,
    pub bulk_in: u8,
    pub bulk_out: u8,
}

/// The RNDIS gadget on stock, claimed and initialized: ready to carry frames.
pub struct RndisLink {
    ctx: *mut c_void,
    handle: *mut c_void,
    ifaces: RndisInterfaces,
    request_id: u32,
    /// The Ethernet address the PC's side of the link uses. RNDIS's
    /// OID_802_3_CURRENT_ADDRESS answers with the host-side address (the Linux
    /// gadget's `host_addr`); the unit's own address is learned by ARP.
    pub mac: [u8; 6],
    /// The largest transfer the device accepts from us: the smaller of its
    /// MaxTransferSize and ours. (What it sends us is bounded by ours, which
    /// it was told in INITIALIZE.)
    pub max_transfer: u32,
}

impl RndisLink {
    /// The link, for a log.
    pub fn describe(&self) -> String {
        let m = self.mac;
        format!(
            "RNDIS link up: control interface {}, data interface {} (bulk in {:#04x}, out {:#04x}), host MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, max transfer {}",
            self.ifaces.control_iface, self.ifaces.data_iface, self.ifaces.bulk_in, self.ifaces.bulk_out,
            m[0], m[1], m[2], m[3], m[4], m[5], self.max_transfer
        )
    }

    /// Open the stock AIO's RNDIS gadget, discover its interfaces, and run the
    /// RNDIS INITIALIZE / query-MAC / set-filter handshake.
    pub fn open(vid: u16, pid: u16) -> Result<RndisLink, String> {
        unsafe {
            let mut ctx: *mut c_void = std::ptr::null_mut();
            if libusb_init(&mut ctx) != 0 {
                return Err("libusb_init failed".into());
            }
            let handle = libusb_open_device_with_vid_pid(ctx, vid, pid);
            if handle.is_null() {
                libusb_exit(ctx);
                return Err(format!(
                    "the RNDIS device {vid:04x}:{pid:04x} could not be opened (not plugged in, or the system refused access to it: the USB lines in the log say which)"
                ));
            }
            let dev = libusb_get_device(handle);
            let ifaces = match crate::loader::rndis_interfaces(dev) {
                Some((control_iface, data_iface, bulk_in, bulk_out)) => {
                    RndisInterfaces { control_iface, data_iface, bulk_in, bulk_out }
                }
                None => {
                    libusb_close(handle);
                    libusb_exit(ctx);
                    return Err("device has no RNDIS control+data interface pair".into());
                }
            };
            // The OS may own the interfaces (Linux rndis_host); detach so we
            // can claim. On macOS nothing is bound, and on Windows WinUSB is
            // (libusb reports detaching as unsupported there): no-ops.
            libusb_detach_kernel_driver(handle, ifaces.control_iface as c_int);
            libusb_detach_kernel_driver(handle, ifaces.data_iface as c_int);
            for iface in [ifaces.control_iface, ifaces.data_iface] {
                let n = libusb_claim_interface(handle, iface as c_int);
                if n != 0 {
                    libusb_close(handle);
                    libusb_exit(ctx);
                    return Err(format!(
                        "could not claim RNDIS interface {iface} (libusb {n}: another driver or program holds it)"
                    ));
                }
            }
            let mut link = RndisLink {
                ctx,
                handle,
                ifaces,
                request_id: 1,
                mac: [0; 6],
                max_transfer: HOST_MAX_TRANSFER,
            };
            if let Err(e) = link.handshake() {
                return Err(e); // Drop releases and closes.
            }
            Ok(link)
        }
    }

    fn next_id(&mut self) -> u32 {
        let id = self.request_id;
        self.request_id = self.request_id.wrapping_add(1);
        id
    }

    /// Send one RNDIS control message and read its completion.
    fn control(&mut self, msg: &[u8]) -> Result<Completion, String> {
        let idx = self.ifaces.control_iface as u16;
        unsafe {
            let n = libusb_control_transfer(
                self.handle,
                CTRL_OUT,
                SEND_ENCAPSULATED_COMMAND,
                0,
                idx,
                msg.as_ptr() as *mut c_uchar,
                msg.len() as u16,
                2000,
            );
            if n < 0 {
                return Err(format!("RNDIS command send failed ({n})"));
            }
            // The device raises an interrupt notification when a response is
            // ready; polling GET_ENCAPSULATED_RESPONSE is simpler and works
            // the same here, with a short retry for the device to be ready.
            let mut resp = vec![0u8; 1025];
            for attempt in 0..50 {
                let got = libusb_control_transfer(
                    self.handle,
                    CTRL_IN,
                    GET_ENCAPSULATED_RESPONSE,
                    0,
                    idx,
                    resp.as_mut_ptr(),
                    resp.len() as u16,
                    2000,
                );
                if got > 0 {
                    if let Some(c) = parse_completion(&resp[..got as usize]) {
                        return Ok(c);
                    }
                }
                if attempt == 49 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err("no RNDIS response".into())
        }
    }

    fn handshake(&mut self) -> Result<(), String> {
        let id = self.next_id();
        let init = self.control(&initialize_msg(id))?;
        if init.msg_type != (MSG_INITIALIZE | CMPLT) || init.status != STATUS_SUCCESS {
            return Err(format!("RNDIS INITIALIZE rejected (status {:#x})", init.status));
        }
        // Keep the smaller of our ceiling and the device's MaxTransferSize.
        if let Some(dev_max) = init.init_max_transfer() {
            if dev_max > 0 {
                self.max_transfer = self.max_transfer.min(dev_max);
            }
        }

        let id = self.next_id();
        let mac = self.control(&query_msg(id, OID_802_3_CURRENT_ADDRESS))?;
        if mac.status != STATUS_SUCCESS || mac.info.len() < 6 {
            return Err("RNDIS did not report a MAC address".into());
        }
        self.mac.copy_from_slice(&mac.info[..6]);

        let id = self.next_id();
        let set = self.control(&set_u32_msg(id, OID_GEN_CURRENT_PACKET_FILTER, PACKET_FILTER))?;
        if set.status != STATUS_SUCCESS {
            return Err(format!("RNDIS set-packet-filter rejected (status {:#x})", set.status));
        }
        Ok(())
    }

    /// Send one Ethernet frame.
    pub fn send_frame(&mut self, frame: &[u8]) -> Result<(), String> {
        let msg = bulk_out_payload(frame);
        if msg.len() > self.max_transfer as usize + 1 {
            return Err(format!("frame of {} bytes is over the link's limit", frame.len()));
        }
        // A busy unit (it is erasing or writing flash) may not take a frame
        // within one transfer's time: that is no failure. What went out
        // stays out, and the rest is sent on, for a few seconds in all.
        let (mut sent, mut timeouts) = (0usize, 0);
        while sent < msg.len() {
            let mut transferred: c_int = 0;
            let n = unsafe {
                libusb_bulk_transfer(
                    self.handle,
                    self.ifaces.bulk_out,
                    msg[sent..].as_ptr() as *mut c_uchar,
                    (msg.len() - sent) as c_int,
                    &mut transferred,
                    1000,
                )
            };
            sent += transferred.max(0) as usize;
            if n == -7 && timeouts < 8 {
                timeouts += 1;
                continue;
            }
            if n != 0 {
                return Err(format!(
                    "RNDIS bulk write failed (libusb {n}, {sent} of {} bytes sent, {timeouts} timeouts)",
                    msg.len()
                ));
            }
        }
        Ok(())
    }

    /// Poll for received Ethernet frames. Returns an empty vec on timeout.
    /// libusb has no zero timeout (0 means wait forever), so 0 waits 1 ms.
    pub fn poll_frames(&mut self, timeout_ms: u32) -> Result<Vec<Vec<u8>>, String> {
        let timeout_ms = timeout_ms.max(1);
        let mut buf = vec![0u8; HOST_MAX_TRANSFER as usize];
        let mut transferred = 0;
        let n = unsafe {
            libusb_bulk_transfer(
                self.handle,
                self.ifaces.bulk_in,
                buf.as_mut_ptr(),
                buf.len() as c_int,
                &mut transferred,
                timeout_ms as c_uint,
            )
        };
        // LIBUSB_ERROR_TIMEOUT (-7) is normal when nothing is waiting.
        if n == -7 {
            return Ok(Vec::new());
        }
        if n != 0 {
            return Err(format!("RNDIS bulk read failed (libusb {n})"));
        }
        Ok(unwrap_packets(&buf[..transferred as usize]))
    }
}

// libusb is thread-safe, and the link is moved whole to the network worker.
unsafe impl Send for RndisLink {}

impl crate::net::FrameLink for RndisLink {
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), String> {
        RndisLink::send_frame(self, frame)
    }
    fn poll_frames(&mut self, timeout_ms: u32) -> Result<Vec<Vec<u8>>, String> {
        RndisLink::poll_frames(self, timeout_ms)
    }
    fn mac(&self) -> [u8; 6] {
        self.mac
    }
    fn max_frame(&self) -> usize {
        (self.max_transfer as usize).saturating_sub(PACKET_HEADER_LEN).min(1514)
    }
}

impl Drop for RndisLink {
    fn drop(&mut self) {
        unsafe {
            let id = self.request_id;
            let halt = halt_msg(id);
            let _ = libusb_control_transfer(
                self.handle,
                CTRL_OUT,
                SEND_ENCAPSULATED_COMMAND,
                0,
                self.ifaces.control_iface as u16,
                halt.as_ptr() as *mut c_uchar,
                halt.len() as u16,
                500,
            );
            libusb_release_interface(self.handle, self.ifaces.control_iface as c_int);
            libusb_release_interface(self.handle, self.ifaces.data_iface as c_int);
            libusb_close(self.handle);
            libusb_exit(self.ctx);
        }
    }
}

// ---- tests -----------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_layout() {
        let m = initialize_msg(7);
        assert_eq!(m.len(), 24);
        assert_eq!(get_u32(&m, 0), Some(MSG_INITIALIZE));
        assert_eq!(get_u32(&m, 4), Some(24));
        assert_eq!(get_u32(&m, 8), Some(7));
        assert_eq!(get_u32(&m, 12), Some(1)); // major
        assert_eq!(get_u32(&m, 20), Some(HOST_MAX_TRANSFER));
    }

    #[test]
    fn query_and_set_layout() {
        let q = query_msg(3, OID_802_3_CURRENT_ADDRESS);
        assert_eq!(q.len(), 28);
        assert_eq!(get_u32(&q, 0), Some(MSG_QUERY));
        assert_eq!(get_u32(&q, 12), Some(OID_802_3_CURRENT_ADDRESS));

        let s = set_u32_msg(4, OID_GEN_CURRENT_PACKET_FILTER, PACKET_FILTER);
        assert_eq!(s.len(), 32);
        assert_eq!(get_u32(&s, 0), Some(MSG_SET));
        assert_eq!(get_u32(&s, 16), Some(4)); // InformationBufferLength
        assert_eq!(get_u32(&s, 20), Some(20)); // InformationBufferOffset
        assert_eq!(get_u32(&s, 28), Some(PACKET_FILTER)); // the value
    }

    #[test]
    fn parse_query_completion_extracts_mac() {
        // A QUERY completion carrying a 6-byte MAC at InformationBufferOffset.
        let mac = [0x02, 0x93, 0x11, 0x00, 0x01, 0x01];
        let mut c = Vec::new();
        put_u32(&mut c, MSG_QUERY | CMPLT);
        put_u32(&mut c, 0); // length placeholder
        put_u32(&mut c, 9); // request id
        put_u32(&mut c, STATUS_SUCCESS);
        put_u32(&mut c, mac.len() as u32); // InformationBufferLength
        put_u32(&mut c, 16); // offset from byte 8 => data at byte 24
        c.extend_from_slice(&mac);
        let len = c.len() as u32;
        c[4..8].copy_from_slice(&len.to_le_bytes());

        let parsed = parse_completion(&c).expect("parse");
        assert_eq!(parsed.msg_type, MSG_QUERY | CMPLT);
        assert_eq!(parsed.request_id, 9);
        assert_eq!(parsed.status, STATUS_SUCCESS);
        assert_eq!(parsed.info, mac);
    }

    #[test]
    fn parse_rejects_overlong_length() {
        let mut c = Vec::new();
        put_u32(&mut c, MSG_SET | CMPLT);
        put_u32(&mut c, 9999); // claims more than present
        put_u32(&mut c, 1);
        put_u32(&mut c, 0);
        assert!(parse_completion(&c).is_none());
    }

    #[test]
    fn packet_wrap_roundtrip() {
        let frame: Vec<u8> = (0..60u8).collect();
        let wrapped = wrap_packet(&frame);
        assert_eq!(wrapped.len(), PACKET_HEADER_LEN + frame.len());
        assert_eq!(get_u32(&wrapped, 0), Some(MSG_PACKET));
        assert_eq!(get_u32(&wrapped, 8), Some(DATA_OFFSET_FROM_FIELD));
        assert_eq!(get_u32(&wrapped, 12), Some(frame.len() as u32));
        let back = unwrap_packets(&wrapped);
        assert_eq!(back, vec![frame]);
    }

    #[test]
    fn a_whole_number_of_usb_packets_gets_one_more_byte() {
        // 44-byte header + 468 = 512: one high-speed packet exactly.
        let exact = bulk_out_payload(&[0u8; 468]);
        assert_eq!(exact.len(), 513);
        assert_eq!(get_u32(&exact, 4), Some(512)); // MessageLength unchanged
        assert_eq!(unwrap_packets(&exact), vec![vec![0u8; 468]]);
        // Otherwise nothing is added.
        assert_eq!(bulk_out_payload(&[0u8; 60]).len(), 104);
    }

    #[test]
    fn unwrap_multiple_packets_in_one_buffer() {
        let a: Vec<u8> = vec![0xAA; 20];
        let b: Vec<u8> = vec![0xBB; 40];
        let mut buf = wrap_packet(&a);
        buf.extend_from_slice(&wrap_packet(&b));
        let back = unwrap_packets(&buf);
        assert_eq!(back, vec![a, b]);
    }

    #[test]
    fn unwrap_stops_on_truncated_tail() {
        let a: Vec<u8> = vec![0xAA; 20];
        let mut buf = wrap_packet(&a);
        // A second header claiming a length past the buffer must be ignored.
        put_u32(&mut buf, MSG_PACKET);
        put_u32(&mut buf, 9999);
        let back = unwrap_packets(&buf);
        assert_eq!(back, vec![a]);
    }
}
