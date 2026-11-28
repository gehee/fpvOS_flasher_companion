//! What a goggle is given after an install, as the web flasher gives it
//! (stages/location.js there): this computer's time zone and country
//! (SET_LOCATION, 200), then its clock (SET_TIME, 201). The zone is the tzdata
//! name, its country and its POSIX TZ string (the units have no tzdata; their
//! C library reads these), from the page's own table (assets/zones.json, made
//! from its zones.js by tools/zones-json.py).

use crate::json::{self, Json};

pub const CMD_SET_LOCATION: u32 = 200;
pub const CMD_SET_TIME: u32 = 201;

#[derive(Debug, Clone, PartialEq)]
pub struct Location {
    pub tz: String,
    pub zone: String,
    pub country: String,
}

fn table() -> &'static Json {
    static TABLE: std::sync::OnceLock<Json> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| json::parse(include_str!("../assets/zones.json")).unwrap_or(Json::Null))
}

/// A fixed offset, for a zone tzdata does not name: <+0530>-5:30 (POSIX counts
/// west of Greenwich as positive).
pub fn fixed_offset(minutes_east: i32) -> String {
    if minutes_east == 0 {
        return "UTC0".into();
    }
    let sign = if minutes_east > 0 { '+' } else { '-' };
    let m = minutes_east.unsigned_abs();
    let (hh, mm) = (m / 60, m % 60);
    let name = if mm != 0 { format!("<{sign}{hh:02}{mm:02}>") } else { format!("<{sign}{hh:02}>") };
    let west = if minutes_east > 0 { "-" } else { "" };
    if mm != 0 { format!("{name}{west}{hh}:{mm:02}") } else { format!("{name}{west}{hh}") }
}

fn plain_zone(zone: &str) -> bool {
    !zone.is_empty()
        && zone.len() < 64
        && zone.chars().all(|c| c.is_ascii_alphanumeric() || "+_/-".contains(c))
}

/// The location for a tzdata zone name (old names too), or with `fallback_tz`
/// (this computer's own rule or offset) for one the table does not have.
pub fn location_for(zone: &str, fallback_tz: impl FnOnce() -> String) -> Location {
    let t = table();
    let name = match t.get("zones").and_then(|z| z.get(zone)) {
        Some(_) => Some(zone.to_string()),
        None => t.get("links").and_then(|l| l.get(zone)).and_then(|v| v.str()).map(str::to_string),
    };
    if let Some(name) = name {
        if let Some(entry) = t.get("zones").and_then(|z| z.get(&name)) {
            let field = |i: usize| entry.arr().get(i).and_then(|v| v.str()).unwrap_or("").to_string();
            return Location { tz: field(1), zone: name, country: field(0) };
        }
    }
    Location { tz: fallback_tz(), zone: if plain_zone(zone) { zone.into() } else { String::new() }, country: String::new() }
}

/// SET_LOCATION's payload: TZ, zone and country, NUL-padded to 64, 64 and 8.
pub fn encode_location(l: &Location) -> Result<Vec<u8>, String> {
    let tz_ok = l.tz.len() >= 4 && l.tz.chars().all(|c| c.is_ascii_alphanumeric() || "+-,.:/<>".contains(c));
    let zone_ok = l.zone.is_empty() || plain_zone(&l.zone);
    let country_ok = l.country.is_empty() || l.country.len() == 2 && l.country.chars().all(|c| c.is_ascii_uppercase());
    if !tz_ok || l.tz.len() >= 64 || !zone_ok || !country_ok {
        return Err(format!("Invalid location: {l:?}"));
    }
    let mut out = vec![0u8; 136];
    out[..l.tz.len()].copy_from_slice(l.tz.as_bytes());
    out[64..64 + l.zone.len()].copy_from_slice(l.zone.as_bytes());
    out[128..128 + l.country.len()].copy_from_slice(l.country.as_bytes());
    Ok(out)
}

/// SET_TIME's payload: milliseconds since 1970 UTC, little-endian.
pub fn encode_time(ms: u64) -> [u8; 8] {
    ms.to_le_bytes()
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Where this computer is.
pub fn host_location() -> Location {
    let zone = platform::zone_name().unwrap_or_default();
    location_for(&zone, platform::own_tz)
}

#[cfg(unix)]
mod platform {
    /// TZ when it names a zone, else what /etc/localtime links to.
    pub fn zone_name() -> Option<String> {
        if let Ok(tz) = std::env::var("TZ") {
            let tz = tz.trim_start_matches(':');
            if !tz.is_empty() && !tz.starts_with('/') {
                return Some(tz.to_string());
            }
        }
        let link = std::fs::read_link("/etc/localtime").ok()?;
        let s = link.to_string_lossy();
        s.find("zoneinfo/").map(|i| s[i + 9..].to_string())
    }

    /// The POSIX TZ string at the end of this computer's zone file (TZif v2+).
    pub fn own_tz() -> String {
        std::fs::read("/etc/localtime")
            .ok()
            .and_then(|b| {
                let text = String::from_utf8_lossy(b.strip_suffix(b"\n")?).into_owned();
                let footer = text.rsplit('\n').next()?.to_string();
                (footer.len() >= 3 && footer.len() < 64 && footer.is_ascii()).then_some(footer)
            })
            .unwrap_or_else(|| "UTC0".into())
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;

    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: [u16; 8],
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: [u16; 8],
        daylight_bias: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn GetTimeZoneInformation(tzi: *mut TimeZoneInformation) -> u32;
    }

    /// The IANA name, from Windows' own ICU (Windows 10 1903 and later).
    pub fn zone_name() -> Option<String> {
        type GetDefault = unsafe extern "C" fn(*mut u16, i32, *mut i32) -> i32;
        let dll: Vec<u16> = "icu.dll\0".encode_utf16().collect();
        unsafe {
            let module = LoadLibraryW(dll.as_ptr());
            if module.is_null() {
                return None;
            }
            let f = GetProcAddress(module, b"ucal_getDefaultTimeZone\0".as_ptr());
            if f.is_null() {
                return None;
            }
            let f: GetDefault = std::mem::transmute(f);
            let mut buf = [0u16; 100];
            let mut err = 0i32;
            let n = f(buf.as_mut_ptr(), buf.len() as i32, &mut err);
            if err > 0 || n <= 0 || n as usize > buf.len() {
                return None;
            }
            Some(String::from_utf16_lossy(&buf[..n as usize]))
        }
    }

    /// The offset now, for a zone the table does not have.
    pub fn own_tz() -> String {
        let mut tzi: TimeZoneInformation = unsafe { std::mem::zeroed() };
        let which = unsafe { GetTimeZoneInformation(&mut tzi) };
        if which == u32::MAX {
            return "UTC0".into();
        }
        let bias = tzi.bias + if which == 2 { tzi.daylight_bias } else { tzi.standard_bias };
        super::fixed_offset(-bias)
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    pub fn zone_name() -> Option<String> {
        None
    }
    pub fn own_tz() -> String {
        "UTC0".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_old_names_and_offsets_as_the_page_gives_them() {
        let none = || -> String { panic!("not asked") };
        assert_eq!(
            location_for("Europe/Paris", none),
            Location { tz: "CET-1CEST,M3.5.0,M10.5.0/3".into(), zone: "Europe/Paris".into(), country: "FR".into() }
        );
        assert_eq!(location_for("Asia/Calcutta", none).zone, "Asia/Kolkata");
        assert_eq!(location_for("US/Pacific", none).tz, "PST8PDT,M3.2.0,M11.1.0");
        assert_eq!(location_for("UTC", none), Location { tz: "UTC0".into(), zone: "Etc/UTC".into(), country: "".into() });
        let mars = location_for("Mars/Olympus", || fixed_offset(330));
        assert_eq!(mars, Location { tz: "<+0530>-5:30".into(), zone: "Mars/Olympus".into(), country: "".into() });
        assert_eq!(fixed_offset(-180), "<-03>3");
        assert_eq!(fixed_offset(0), "UTC0");
        assert_eq!(location_for("bad zone; x", || "UTC0".into()).zone, "");
        assert!(host_location().tz.len() >= 3);
    }

    #[test]
    fn payloads() {
        let p = encode_location(&location_for("Europe/Paris", || unreachable!())).unwrap();
        assert_eq!(p.len(), 136);
        assert_eq!(&p[..27], b"CET-1CEST,M3.5.0,M10.5.0/3\0");
        assert_eq!(&p[64..77], b"Europe/Paris\0");
        assert_eq!(&p[128..131], b"FR\0");
        assert!(encode_location(&Location { tz: "UTC0'".into(), zone: "".into(), country: "".into() }).is_err());
        assert_eq!(u64::from_le_bytes(encode_time(1795000000123)), 1795000000123);
    }
}
