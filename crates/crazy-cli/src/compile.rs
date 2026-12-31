//! Compiles init and the services for the board with Cargo.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};

use crate::config::{Config, Source};

/// Where `crazy-init` comes from when `crazy.toml` has no `[init]` section.
pub(crate) const DEFAULT_INIT_GIT: &str = "https://github.com/jmnser/crazy";

/// Compiled binaries for one image.
#[derive(Debug, Clone)]
pub(crate) struct Binaries {
    pub init: PathBuf,
    pub services: Vec<(String, PathBuf)>,
}

/// Builds init and all services.
pub(crate) fn build_all(config: &Config) -> Result<Binaries> {
    let target = config.board.target();
    let target_dir = config.state_dir().join("target");
    let mut init_source = config.init.clone();
    if init_source.path.is_none() && init_source.git.is_none() && init_source.binary.is_none() {
        init_source.git = Some(DEFAULT_INIT_GIT.to_owned());
        // A released CLI builds the init of its own release.
        if init_source.rev.is_none() && option_env!("CRAZY_VERSION").is_some() {
            init_source.rev = Some(format!("v{}", crate::VERSION));
        }
    }
    if init_source.package.is_none() {
        init_source.package = Some("crazy-init".to_owned());
    }
    out!("building crazy-init for {target}");
    let init = build(config, &init_source, "crazy-init", "init", &target_dir)?;
    let mut services = Vec::new();
    for service in &config.services {
        out!("building service {}", service.name);
        let bin = build(
            config,
            &service.source,
            &service.name,
            &service.name,
            &target_dir,
        )?;
        services.push((service.name.clone(), bin));
    }
    Ok(Binaries { init, services })
}

fn build(
    config: &Config,
    source: &Source,
    default_bin: &str,
    label: &str,
    target_dir: &Path,
) -> Result<PathBuf> {
    let target = config.board.target();
    let bin = source.bin.as_deref().unwrap_or(default_bin);
    if let Some(binary) = &source.binary {
        let path = config.resolve(binary);
        if !path.is_file() {
            bail!("{label}: binary {} does not exist", path.display());
        }
        return Ok(path);
    }

    let mut cmd = Command::new("cargo");
    let output = if let Some(path) = &source.path {
        let dir = config.resolve(path);
        check_target_installed(&dir, target)?;
        cmd.current_dir(&dir)
            .args(["build", "--release", "--target", target, "--bin", bin])
            .env("CARGO_TARGET_DIR", target_dir);
        target_dir.join(target).join("release").join(bin)
    } else if let Some(git) = &source.git {
        check_target_installed(&config.dir, target)?;
        let root = config.state_dir().join("install").join(label);
        cmd.current_dir(&config.dir)
            .args([
                "install", "--locked", "--force", "--git", git, "--target", target, "--bin", bin,
            ])
            .arg("--root")
            .arg(&root)
            .arg("--target-dir")
            .arg(target_dir);
        if let Some(rev) = &source.rev {
            cmd.args(["--rev", rev]);
        }
        root.join("bin").join(bin)
    } else {
        bail!("{label}: set path, git or binary");
    };
    if let Some(package) = &source.package {
        if source.git.is_some() {
            cmd.arg(package);
        } else {
            cmd.args(["--package", package]);
        }
    }
    set_linker(&mut cmd, target);
    let status = cmd
        .status()
        .with_context(|| format!("{label}: run cargo"))?;
    if !status.success() {
        bail!("{label}: cargo failed with {status}");
    }
    if !output.is_file() {
        bail!("{label}: cargo did not produce {}", output.display());
    }
    Ok(output)
}

/// Links static musl binaries with `rust-lld`, so no C cross toolchain is needed. A linker
/// configured by the user wins.
fn set_linker(cmd: &mut Command, target: &str) {
    let var = format!(
        "CARGO_TARGET_{}_LINKER",
        target.to_uppercase().replace('-', "_")
    );
    if std::env::var_os(&var).is_none() {
        cmd.env(var, "rust-lld");
    }
}

fn check_target_installed(dir: &Path, target: &str) -> Result<()> {
    let output = Command::new("rustc")
        .current_dir(dir)
        .args(["--print", "sysroot"])
        .output()
        .context("run rustc --print sysroot")?;
    let sysroot = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    if !sysroot.join("lib/rustlib").join(target).is_dir() {
        bail!("Rust target {target} is not installed, run: rustup target add {target}");
    }
    Ok(())
}
