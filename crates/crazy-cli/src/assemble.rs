//! Puts compiled binaries, the kernel and the firmware together into a slot and an image.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use crazy_core::boot::{self, BootState, Slot};
use crazy_core::config::{Http, Network, RuntimeConfig, Service};
use crazy_core::modules::{self, ModuleDeps};
use crazy_image::disk::{self, Layout};
use crazy_image::fat::Source;
use crazy_image::initramfs::Initramfs;
use crazy_image::slot::SlotFiles;

use crate::compile::Binaries;
use crate::config::{Config, parse_size};

/// Build metadata baked into the image.
#[derive(Debug, Clone)]
pub(crate) struct BuildInfo {
    pub version: String,
    pub epoch: u64,
    pub token_sha256: String,
    pub wifi: Option<crazy_core::config::Wifi>,
}

/// Builds the files of one slot. The initramfs is written to the state directory.
pub(crate) fn build_slot(config: &Config, bins: &Binaries, info: &BuildInfo) -> Result<SlotFiles> {
    let state_dir = config.state_dir();
    fs::create_dir_all(&state_dir).with_context(|| format!("create {}", state_dir.display()))?;
    let initramfs_path = state_dir.join(boot::INITRAMFS_FILE);
    let file = fs::File::create(&initramfs_path)
        .with_context(|| format!("create {}", initramfs_path.display()))?;
    initramfs(config, bins, info)?.write(std::io::BufWriter::new(file))?;

    let kernel = config.resolve(&config.kernel.image);
    if !kernel.is_file() {
        bail!("kernel image {} does not exist", kernel.display());
    }
    let mut slot = SlotFiles::default();
    slot.add(boot::KERNEL_FILE, Source::Path(kernel));
    slot.add(boot::INITRAMFS_FILE, Source::Path(initramfs_path));
    slot.add(boot::CMDLINE_FILE, cmdline(config, Slot::A, None).into());
    slot.add(
        boot::CONFIG_TXT,
        boot::render_config_txt(config.board, Slot::A, &config.kernel.config_txt).into(),
    );
    for (rel, path) in firmware(config)?.slot {
        slot.add(rel, Source::Path(path));
    }
    Ok(slot)
}

/// The kernel command line of a slot. Init rewrites the slot and disk values on update.
pub(crate) fn cmdline(config: &Config, slot: Slot, disk: Option<u32>) -> String {
    let base = format!(
        "{} {} panic=10",
        config.board.base_cmdline(),
        config.kernel.cmdline
    );
    let disk = disk.map_or_default(|d| format!("{d:08x}"));
    let values = [
        (crazy_core::CMDLINE_SLOT, slot.as_str()),
        (crazy_core::CMDLINE_DISK, disk.as_str()),
    ];
    let mut line = boot::set_cmdline_values(&base, &values);
    line.push('\n');
    line
}

fn initramfs(config: &Config, bins: &Binaries, info: &BuildInfo) -> Result<Initramfs> {
    let mut fs = Initramfs::with_base();
    fs.file(
        crazy_core::INIT_PATH,
        0o755,
        Source::Path(bins.init.clone()),
    )?;
    let modules = add_modules(config, &mut fs)?;
    if let Some(dir) = &config.kernel.lib_firmware_dir {
        let dir = config.resolve(dir);
        let mut files = Vec::new();
        walk(&dir, &dir, &mut files)?;
        for (rel, path) in files {
            fs.file(&format!("lib/firmware/{rel}"), 0o644, Source::Path(path))?;
        }
    }
    let mut services = Vec::new();
    for ((name, bin), service) in bins.services.iter().zip(&config.services) {
        let path = format!("{}/{name}", crazy_core::SERVICES_DIR);
        fs.file(&path, 0o755, Source::Path(bin.clone()))?;
        services.push(Service {
            name: name.clone(),
            path,
            settings: service.settings.clone(),
        });
    }
    let runtime = RuntimeConfig {
        board: config.board,
        hostname: config.hostname.clone(),
        version: info.version.clone(),
        modules,
        network: Network {
            dhcp: config.network.dhcp.clone(),
            wifi: info.wifi.clone(),
        },
        ntp_servers: config.network.ntp.clone(),
        sysctl: config.sysctl.clone(),
        http: Http {
            listen: config.http.listen,
            token_sha256: info.token_sha256.clone(),
        },
        build_epoch: info.epoch,
        commit_after_secs: config.commit_after_secs,
        trial_deadline_secs: config.trial_deadline_secs,
        watchdog: config.watchdog,
        services,
    };
    fs.file(
        crazy_core::RUNTIME_CONFIG_PATH,
        // Root only: it can hold the Wi-Fi key, and services run unprivileged.
        0o600,
        runtime.render()?.into(),
    )?;
    fs.file(
        "etc/hostname",
        0o644,
        format!("{}\n", config.hostname).into(),
    )?;
    fs.file(
        "etc/passwd",
        0o644,
        "root:x:0:0:root:/:/sbin/nologin\ncrazy:x:1000:1000:service:/tmp:/sbin/nologin\n".into(),
    )?;
    fs.file(
        "etc/group",
        0o644,
        "root:x:0:\ntty:x:5:\ncrazy:x:1000:\n".into(),
    )?;
    Ok(fs)
}

/// Adds the configured modules and their dependencies. Returns the modules init must load:
/// names that `modules.dep` does not list are built into the kernel or missing, and skipped.
fn add_modules(config: &Config, fs: &mut Initramfs) -> Result<Vec<String>> {
    let (Some(dir), false) = (&config.kernel.modules_dir, config.kernel.modules.is_empty()) else {
        return Ok(Vec::new());
    };
    let dir = config.resolve(dir);
    let release = dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("kernel.modules_dir must end in the kernel release, like lib/modules/6.6.31")?;
    let dep_text = fs::read_to_string(dir.join("modules.dep"))
        .with_context(|| format!("read {}/modules.dep", dir.display()))?;
    let deps = ModuleDeps::parse(&dep_text);
    let (found, missing): (Vec<&String>, Vec<&String>) = config
        .kernel
        .modules
        .iter()
        .partition(|m| deps.find(m).is_some());
    for name in missing {
        out!("module {name} is not in modules.dep, assuming it is built in");
    }
    let paths = deps.resolve(found.iter().map(|s| s.as_str()))?;
    let prefix = format!("lib/modules/{release}");
    for path in &paths {
        let data = decompress(&dir.join(path))?;
        let dest = format!("{prefix}/{}", modules::plain_path(path));
        fs.file(&dest, 0o644, Source::Bytes(data))?;
    }
    fs.file(
        &format!("{prefix}/modules.dep"),
        0o644,
        deps.render_subset(&paths).into(),
    )?;
    Ok(found.into_iter().cloned().collect())
}

/// Reads a kernel module, decompressing `.xz`, `.zst` and `.gz`.
fn decompress(path: &Path) -> Result<Vec<u8>> {
    let raw = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut out = Vec::new();
    let ctx = || format!("decompress {}", path.display());
    match path.extension().and_then(|e| e.to_str()) {
        Some("xz") => lzma_rs::xz_decompress(&mut &raw[..], &mut out).with_context(ctx)?,
        Some("zst") => {
            let mut decoder =
                ruzstd::decoding::StreamingDecoder::new(&raw[..]).with_context(ctx)?;
            std::io::Read::read_to_end(&mut decoder, &mut out).with_context(ctx)?;
        }
        Some("gz") => {
            std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&raw[..]), &mut out)
                .with_context(ctx)?;
        }
        _ => return Ok(raw),
    }
    Ok(out)
}

/// Raspberry Pi firmware files, split into those shared by both slots and those that belong
/// to a kernel and therefore to a slot (device trees and overlays).
#[derive(Debug, Default)]
struct Firmware {
    root: Vec<(String, PathBuf)>,
    slot: Vec<(String, PathBuf)>,
}

fn firmware(config: &Config) -> Result<Firmware> {
    let mut fw = Firmware::default();
    let Some(dir) = &config.kernel.firmware_dir else {
        return Ok(fw);
    };
    let dir = config.resolve(dir);
    let mut files = Vec::new();
    walk(&dir, &dir, &mut files)?;
    files.sort();
    for (rel, path) in files {
        let name = rel.rsplit('/').next().unwrap_or(&rel);
        let ext = Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        let is_kernel = name.starts_with("kernel") && ext.eq_ignore_ascii_case("img");
        let generated = ["config.txt", "cmdline.txt", "tryboot.txt"].contains(&name);
        if is_kernel || generated || name.starts_with("initramfs") {
            continue;
        }
        if rel.starts_with("overlays/") || ext.eq_ignore_ascii_case("dtb") {
            fw.slot.push((rel, path));
        } else {
            fw.root.push((rel, path));
        }
    }
    Ok(fw)
}

fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            walk(base, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(base)?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
    Ok(())
}

/// Writes a complete disk image with `slot` installed as slot `a`.
pub(crate) fn write_image(
    config: &Config,
    slot: &SlotFiles,
    output: &Path,
    signature: u32,
) -> Result<()> {
    let layout = Layout {
        boot_bytes: parse_size(&config.image.boot_size)?,
        total_bytes: parse_size(&config.image.size)?,
    };
    let mut files: Vec<(String, Source)> = firmware(config)?
        .root
        .into_iter()
        .map(|(rel, path)| (rel, Source::Path(path)))
        .collect();
    for (rel, source) in &slot.files {
        let source = if rel == boot::CMDLINE_FILE {
            cmdline(config, Slot::A, Some(signature)).into()
        } else {
            source.clone()
        };
        files.push((format!("{}/{rel}", Slot::A), source));
    }
    let config_txt = boot::render_config_txt(config.board, Slot::A, &config.kernel.config_txt);
    files.push((boot::CONFIG_TXT.to_owned(), config_txt.into()));
    files.push((
        boot::STATE_FILE.to_owned(),
        BootState::new(Slot::A).render().into(),
    ));
    disk::create(
        output,
        signature,
        layout,
        config.image.persistent,
        &files,
        &[Slot::B.as_str()],
    )?;
    Ok(())
}
