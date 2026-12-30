//! Thin wrappers around the syscalls and ioctls that `nix` does not cover.
#![expect(unsafe_code, reason = "raw syscalls and ioctls without safe bindings")]

use std::ffi::CString;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, OwnedFd};

/// `finit_module` flag: the kernel decompresses the module itself.
const MODULE_INIT_COMPRESSED_FILE: libc::c_uint = 4;

/// Converts an ioctl request number to the libc's parameter type, which differs between glibc
/// (`c_ulong`) and musl (`c_int`).
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::unnecessary_cast,
    reason = "the type differs per libc, request numbers fit in 32 bits"
)]
const fn request(nr: libc::c_ulong) -> libc::Ioctl {
    nr as libc::Ioctl
}

fn check(ret: libc::c_long) -> io::Result<()> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Loads a kernel module from an open file.
pub(crate) fn finit_module(file: &std::fs::File, compressed: bool) -> io::Result<()> {
    let flags = if compressed {
        MODULE_INIT_COMPRESSED_FILE
    } else {
        0
    };
    let params = c"";
    // SAFETY: the fd is open for the whole call and `params` is a valid NUL-terminated string.
    check(unsafe {
        libc::syscall(
            libc::SYS_finit_module,
            file.as_raw_fd(),
            params.as_ptr(),
            flags,
        )
    })
}

/// Reboots with an argument string, such as `0 tryboot` for the Pi firmware.
pub(crate) fn reboot_with_arg(arg: &str) -> io::Result<()> {
    let arg = CString::new(arg).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: LINUX_REBOOT_CMD_RESTART2 reads one NUL-terminated string, which outlives the call.
    check(unsafe {
        libc::syscall(
            libc::SYS_reboot,
            libc::LINUX_REBOOT_MAGIC1,
            libc::LINUX_REBOOT_MAGIC2,
            libc::LINUX_REBOOT_CMD_RESTART2,
            arg.as_ptr(),
        )
    })
}

/// Drops to `uid`/`gid` in a freshly forked child, keeping only the capabilities in `caps` as
/// ambient capabilities. Without capabilities, it also sets `no_new_privs`.
///
/// Only async-signal-safe syscalls, no allocation: this runs between `fork` and `exec`.
pub(crate) fn drop_privileges(uid: u32, gid: u32, caps: &[u32]) -> io::Result<()> {
    let mask = caps.iter().fold(0u64, |m, &c| m | (1u64 << c));
    // SAFETY: every call below takes plain integers or pointers to locals that outlive it.
    unsafe {
        check(libc::prctl(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0).into())?;
        check(libc::setgroups(0, std::ptr::null()).into())?;
        check(libc::setresgid(gid, gid, gid).into())?;
        check(libc::setresuid(uid, uid, uid).into())?;

        let mut header = libc::__user_cap_header_struct {
            version: libc::_LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        #[expect(clippy::cast_possible_truncation, reason = "split into 32-bit halves")]
        let (low, high) = (mask as u32, (mask >> 32) as u32);
        let data = [
            libc::__user_cap_data_struct {
                effective: low,
                permitted: low,
                inheritable: low,
            },
            libc::__user_cap_data_struct {
                effective: high,
                permitted: high,
                inheritable: high,
            },
        ];
        check(libc::syscall(
            libc::SYS_capset,
            &raw mut header,
            data.as_ptr(),
        ))?;
        for &cap in caps {
            check(
                libc::prctl(
                    libc::PR_CAP_AMBIENT,
                    libc::PR_CAP_AMBIENT_RAISE,
                    libc::c_ulong::from(cap),
                    0,
                    0,
                )
                .into(),
            )?;
        }
        if caps.is_empty() {
            check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0).into())?;
        }
    }
    Ok(())
}

fn ifreq(name: &str) -> io::Result<libc::ifreq> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() >= libc::IFNAMSIZ {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "bad interface name",
        ));
    }
    // SAFETY: `ifreq` is plain old data, for which all zero bytes is a valid value.
    let mut req: libc::ifreq = unsafe { std::mem::zeroed() };
    for (dst, &src) in req.ifr_name.iter_mut().zip(bytes) {
        #[allow(
            clippy::cast_possible_wrap,
            clippy::unnecessary_cast,
            reason = "c_char is i8 on x86_64 and u8 on aarch64"
        )]
        let byte = src as libc::c_char;
        *dst = byte;
    }
    Ok(req)
}

fn sockaddr(addr: Ipv4Addr) -> libc::sockaddr {
    let sin = libc::sockaddr_in {
        sin_family: libc::sa_family_t::try_from(libc::AF_INET).unwrap_or_default(),
        sin_port: 0,
        sin_addr: libc::in_addr {
            s_addr: u32::from(addr).to_be(),
        },
        sin_zero: [0; 8],
    };
    // SAFETY: `sockaddr_in` and `sockaddr` have the same size, and the kernel reads the
    // family field to interpret the rest.
    unsafe { std::mem::transmute::<libc::sockaddr_in, libc::sockaddr>(sin) }
}

fn ioctl(sock: &OwnedFd, req: libc::Ioctl, arg: *mut libc::c_void) -> io::Result<()> {
    // SAFETY: callers pass a pointer to the struct type the request expects, alive for the call.
    check(unsafe { libc::ioctl(sock.as_raw_fd(), req, arg) }.into())
}

fn inet_socket() -> io::Result<OwnedFd> {
    let sock = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    Ok(sock.into())
}

/// Sets an interface up.
pub(crate) fn link_up(name: &str) -> io::Result<()> {
    let sock = inet_socket()?;
    let mut req = ifreq(name)?;
    ioctl(&sock, request(libc::SIOCGIFFLAGS), (&raw mut req).cast())?;
    // SAFETY: SIOCGIFFLAGS filled the flags member of the union.
    unsafe {
        req.ifr_ifru.ifru_flags |= libc::c_short::try_from(libc::IFF_UP).unwrap_or_default();
    }
    ioctl(&sock, request(libc::SIOCSIFFLAGS), (&raw mut req).cast())
}

/// Assigns an IPv4 address and netmask to an interface.
pub(crate) fn set_ipv4(name: &str, addr: Ipv4Addr, netmask: Ipv4Addr) -> io::Result<()> {
    let sock = inet_socket()?;
    let mut req = ifreq(name)?;
    req.ifr_ifru.ifru_addr = sockaddr(addr);
    ioctl(&sock, request(libc::SIOCSIFADDR), (&raw mut req).cast())?;
    let mut req = ifreq(name)?;
    req.ifr_ifru.ifru_netmask = sockaddr(netmask);
    ioctl(&sock, request(libc::SIOCSIFNETMASK), (&raw mut req).cast())
}

/// Adds a default route via `gateway` on interface `name`. An existing route is not an error.
pub(crate) fn add_default_route(name: &str, gateway: Ipv4Addr) -> io::Result<()> {
    let sock = inet_socket()?;
    let dev = CString::new(name).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `rtentry` is plain old data, for which all zero bytes is a valid value.
    let mut rt: libc::rtentry = unsafe { std::mem::zeroed() };
    rt.rt_dst = sockaddr(Ipv4Addr::UNSPECIFIED);
    rt.rt_genmask = sockaddr(Ipv4Addr::UNSPECIFIED);
    rt.rt_gateway = sockaddr(gateway);
    rt.rt_flags = libc::RTF_UP | libc::RTF_GATEWAY;
    rt.rt_dev = dev.as_ptr().cast_mut();
    match ioctl(&sock, request(libc::SIOCADDRT), (&raw mut rt).cast()) {
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(()),
        other => other,
    }
}

/// Sets the hardware watchdog timeout in seconds and returns the timeout the driver accepted.
pub(crate) fn watchdog_set_timeout(fd: &std::fs::File, secs: i32) -> io::Result<i32> {
    // `_IOWR('W', 6, int)` from `linux/watchdog.h`.
    const WDIOC_SETTIMEOUT: libc::Ioctl = request(0xc004_5706);
    let mut value: libc::c_int = secs;
    // SAFETY: WDIOC_SETTIMEOUT reads and writes one int, which outlives the call.
    check(unsafe { libc::ioctl(fd.as_raw_fd(), WDIOC_SETTIMEOUT, &raw mut value) }.into())?;
    Ok(value)
}
