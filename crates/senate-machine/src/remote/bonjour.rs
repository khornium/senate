//! The listener on the local network's Bonjour (`_senate._tcp`), so a
//! paired phone finds this Mac again when its address changes, and a new
//! one finds it to pair.
//!
//! The record names the protocol version and the first 16 hex digits of
//! the host key pin (`v=11`, `host_pin=…`); a device matches it against the
//! pin it holds and still checks the whole key on connecting. It is
//! registered on the interface that has the listener's address, under the
//! computer's own name, while the listener is up. Nothing is advertised
//! for a loopback listener, or off macOS.

use std::net::SocketAddr;

/// The service type a device browses for.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const SERVICE: &str = "_senate._tcp";

/// The TXT record: `v=` and `host_pin=`, each a length-prefixed string.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn txt(host_pin: &str) -> Vec<u8> {
    let mut record = Vec::new();
    for entry in [
        format!("v={}", super::VERSION),
        format!("host_pin={}", &host_pin[..host_pin.len().min(16)]),
    ] {
        record.push(u8::try_from(entry.len()).unwrap_or(u8::MAX));
        record.extend_from_slice(entry.as_bytes());
    }
    record
}

/// A registration, withdrawn when dropped.
pub(crate) struct Advertisement {
    #[cfg(target_os = "macos")]
    _registered: imp::Registration,
}

/// Advertise the listener at `at`; `None` when there is nothing to
/// advertise (loopback, another platform) or mDNSResponder refused.
pub(crate) fn advertise(at: SocketAddr, host_pin: &str) -> Option<Advertisement> {
    if at.ip().is_loopback() || at.ip().is_unspecified() {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        match imp::Registration::new(at, &txt(host_pin)) {
            Ok(registered) => Some(Advertisement {
                _registered: registered,
            }),
            Err(code) => {
                tracing::warn!(code, "could not advertise the remote listener on Bonjour");
                None
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = host_pin;
        None
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod imp {
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::net::{IpAddr, SocketAddr};

    type ServiceRef = *mut c_void;

    // dns_sd.h, in libSystem.
    unsafe extern "C" {
        fn DNSServiceRegister(
            service: *mut ServiceRef,
            flags: u32,
            interface: u32,
            name: *const c_char,
            regtype: *const c_char,
            domain: *const c_char,
            host: *const c_char,
            port: u16,
            txt_len: u16,
            txt: *const c_void,
            callback: Option<unsafe extern "C" fn()>,
            context: *mut c_void,
        ) -> i32;
        fn DNSServiceRefDeallocate(service: ServiceRef);
    }

    pub(super) struct Registration(ServiceRef);

    // The reference is only deallocated, once, by its owner.
    unsafe impl Send for Registration {}
    unsafe impl Sync for Registration {}

    impl Registration {
        pub(super) fn new(at: SocketAddr, txt: &[u8]) -> Result<Self, i32> {
            let regtype = CString::new(super::SERVICE).map_err(|_| -1)?;
            let mut service: ServiceRef = std::ptr::null_mut();
            // No name (the computer's), default domain and host. No
            // callback: the registration stands without one, and its
            // reference is only deallocated.
            let error = unsafe {
                DNSServiceRegister(
                    &mut service,
                    0,
                    interface_of(at.ip()),
                    std::ptr::null(),
                    regtype.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    at.port().to_be(),
                    u16::try_from(txt.len()).map_err(|_| -1)?,
                    txt.as_ptr().cast(),
                    None,
                    std::ptr::null_mut(),
                )
            };
            if error != 0 || service.is_null() {
                return Err(error);
            }
            Ok(Self(service))
        }
    }

    impl Drop for Registration {
        fn drop(&mut self) {
            unsafe { DNSServiceRefDeallocate(self.0) }
        }
    }

    /// The index of the interface that has `ip`, or 0 (every interface).
    fn interface_of(ip: IpAddr) -> u32 {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if unsafe { libc::getifaddrs(&mut list) } != 0 {
            return 0;
        }
        let mut index = 0;
        let mut at = list;
        while !at.is_null() {
            let entry = unsafe { &*at };
            at = entry.ifa_next;
            if entry.ifa_addr.is_null() || entry.ifa_name.is_null() {
                continue;
            }
            let address = unsafe { &*entry.ifa_addr };
            let found = match i32::from(address.sa_family) {
                libc::AF_INET => {
                    let v4 = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in>() };
                    IpAddr::from(u32::from_be(v4.sin_addr.s_addr).to_be_bytes()) == ip
                }
                libc::AF_INET6 => {
                    let v6 = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in6>() };
                    IpAddr::from(v6.sin6_addr.s6_addr) == ip
                }
                _ => false,
            };
            if found {
                let name = unsafe { CStr::from_ptr(entry.ifa_name) };
                index = unsafe { libc::if_nametoindex(name.as_ptr()) };
                break;
            }
        }
        unsafe { libc::freeifaddrs(list) };
        index
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Registers on the real network for a moment and browses for it.
        #[test]
        #[ignore = "advertises on the local network"]
        fn registration_is_seen_by_a_browser() {
            let output = std::process::Command::new("/usr/sbin/ipconfig")
                .args(["getifaddr", "en0"])
                .output()
                .unwrap();
            let ip = String::from_utf8(output.stdout).unwrap();
            let at = SocketAddr::new(ip.trim().parse().unwrap(), 47_123);
            let _registered = Registration::new(at, &super::super::txt(&"c".repeat(64))).unwrap();
            let mut browse = std::process::Command::new("/usr/bin/dns-sd")
                .args(["-L", &hostname(), super::super::SERVICE, "local"])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            std::thread::sleep(std::time::Duration::from_secs(2));
            browse.kill().unwrap();
            let out = browse.wait_with_output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                text.contains(":47123") && text.contains("host_pin=cccccccccccccccc"),
                "{text}"
            );
        }

        fn hostname() -> String {
            let out = std::process::Command::new("/usr/sbin/scutil")
                .args(["--get", "ComputerName"])
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        #[test]
        fn loopback_is_found_on_its_own_interface() {
            assert_ne!(interface_of("127.0.0.1".parse().unwrap()), 0);
            assert_eq!(interface_of("192.0.2.77".parse().unwrap()), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_names_the_version_and_a_pin_prefix() {
        let record = txt(&"ab".repeat(32));
        let version = format!("v={}", super::super::VERSION);
        assert_eq!(version, "v=11");
        let pin = 1 + version.len();
        assert_eq!(record[0] as usize, version.len());
        assert_eq!(&record[1..pin], version.as_bytes());
        assert_eq!(record[pin] as usize, "host_pin=".len() + 16);
        assert_eq!(
            &record[pin + 1..],
            format!("host_pin={}", "ab".repeat(8)).as_bytes()
        );
        assert!(advertise("127.0.0.1:9443".parse().unwrap(), "ab").is_none());
    }
}
