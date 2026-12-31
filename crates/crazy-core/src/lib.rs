//! Types shared by the crazyOS init (`crazy-init`) and the build tool (`crazy`).
//!
//! Everything here is plain data plus pure functions, so both sides agree on formats and the
//! update logic can be tested without a device.

pub mod api;
pub mod board;
pub mod boot;
pub mod caps;
pub mod config;
pub mod modules;

/// The version of a release build. The release sets `CRAZY_VERSION`, snapshots leave it empty.
pub const RELEASE: Option<&str> = match option_env!("CRAZY_VERSION") {
    Some(version) if !version.is_empty() => Some(version),
    _ => None,
};

/// The release version, or the crate version outside a release.
pub const VERSION: &str = match RELEASE {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// Kernel command line key that names the slot a kernel was booted from.
pub const CMDLINE_SLOT: &str = "crazy.slot";
/// Kernel command line key holding the MBR disk signature (8 hex digits) of the boot disk.
pub const CMDLINE_DISK: &str = "crazy.disk";
/// Kernel command line flag set by the QEMU runner to mark a one-shot trial boot.
pub const CMDLINE_TRYBOOT: &str = "crazy.tryboot";
/// Path of the runtime config inside the initramfs.
pub const RUNTIME_CONFIG_PATH: &str = "/etc/crazy/config.toml";
/// Directory that holds service binaries inside the initramfs.
pub const SERVICES_DIR: &str = "/crazy/services";
/// Path of the init binary inside the initramfs.
pub const INIT_PATH: &str = "/init";
/// HTTP header carrying the hex SHA-256 of an uploaded slot archive.
pub const HEADER_SHA256: &str = "x-crazy-sha256";
