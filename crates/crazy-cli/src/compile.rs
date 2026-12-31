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
    let init_source = init_source(&config.init, crazy_core::RELEASE);
    let init_version = if init_source.path.is_some() {
        std::env::var("CRAZY_VERSION").ok()
    } else {
        init_version(&init_source, crazy_core::RELEASE).map(str::to_owned)
    };
    out!("building crazy-init for {target}");
    let init = build(
        config,
        &init_source,
        "crazy-init",
        "init",
        &target_dir,
        init_version.as_deref(),
    )?;
    let mut services = Vec::new();
    for service in &config.services {
        out!("building service {}", service.name);
        let bin = build(
            config,
            &service.source,
            &service.name,
            &service.name,
            &target_dir,
            None,
        )?;
        services.push((service.name.clone(), bin));
    }
    Ok(Binaries { init, services })
}

/// Completes the `[init]` source: without one, init comes from this repository, at the release
/// tag when the CLI is a release build.
fn init_source(init: &Source, release: Option<&str>) -> Source {
    let mut source = init.clone();
    if source.path.is_none() && source.git.is_none() && source.binary.is_none() {
        source.git = Some(DEFAULT_INIT_GIT.to_owned());
        source.rev = source.rev.or_else(|| release.map(|v| format!("v{v}")));
    }
    source
        .package
        .get_or_insert_with(|| "crazy-init".to_owned());
    source
}

/// The release version that init built from `source` reports: the release when `source` is the
/// default init at the release tag.
fn init_version<'r>(source: &Source, release: Option<&'r str>) -> Option<&'r str> {
    release.filter(|v| {
        source.git.as_deref() == Some(DEFAULT_INIT_GIT)
            && source.rev.as_deref() == Some(format!("v{v}").as_str())
    })
}

/// Builds one binary. `version` becomes `CRAZY_VERSION`, and without one the variable is
/// removed, so a release version never ends up in a service.
fn build(
    config: &Config,
    source: &Source,
    default_bin: &str,
    label: &str,
    target_dir: &Path,
    version: Option<&str>,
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
    // The cache directory of a git source and the commit it holds, pruned after a good build.
    let mut git_cache = None;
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
            .arg(&root);
        // Cargo identifies the workspace crates of a git package by name and version only, so
        // a target directory shared across commits reuses crates built from an older commit.
        // Each commit gets its own, and only the newest is kept.
        if let Some(commit) = resolve_commit(git, source.rev.as_deref()) {
            let cache = config.state_dir().join("git-target").join(label);
            cmd.args(["--rev", &commit])
                .arg("--target-dir")
                .arg(cache.join(&commit));
            git_cache = Some((cache, commit));
        } else if let Some(rev) = &source.rev {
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
    match version {
        Some(version) => cmd.env("CRAZY_VERSION", version),
        None => cmd.env_remove("CRAZY_VERSION"),
    };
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
    if let Some((cache, commit)) = git_cache {
        remove_other_entries(&cache, &commit);
    }
    Ok(output)
}

/// Deletes everything in `dir` except `keep`. A missing `dir` is fine.
fn remove_other_entries(dir: &Path, keep: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten().filter(|e| e.file_name() != keep) {
        if let Err(e) = std::fs::remove_dir_all(entry.path()) {
            out!("warning: remove {}: {e}", entry.path().display());
        }
    }
}

/// Resolves `rev`, or the default branch without one, to a commit of the repository at `git`.
/// Returns `None` if `git ls-remote` fails or no branch or tag matches. Git never prompts for
/// credentials here: cargo reports those problems itself.
fn resolve_commit(git: &str, rev: Option<&str>) -> Option<String> {
    if let Some(rev) = rev.filter(|r| r.len() == 40 && r.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Some(rev.to_owned());
    }
    let patterns = match rev {
        None => vec!["HEAD".to_owned()],
        Some(rev) => vec![format!("refs/tags/{rev}*"), format!("refs/heads/{rev}")],
    };
    let output = Command::new("git")
        .args(["ls-remote", "--", git])
        .args(&patterns)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    commit_of(&String::from_utf8_lossy(&output.stdout), rev)
}

/// Picks the commit of `rev` from `git ls-remote` output. A tag's peeled commit wins over the
/// tag object, and `None` stands for `HEAD`.
fn commit_of(refs: &str, rev: Option<&str>) -> Option<String> {
    let wanted: Vec<String> = match rev {
        None => vec!["HEAD".to_owned()],
        Some(rev) => vec![
            format!("refs/tags/{rev}^{{}}"),
            format!("refs/tags/{rev}"),
            format!("refs/heads/{rev}"),
        ],
    };
    wanted.iter().find_map(|name| {
        refs.lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(_, r)| r == name)
            .map(|(sha, _)| sha.to_owned())
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_init_follows_the_release() {
        let release = init_source(&Source::default(), Some("0.2.0"));
        assert_eq!(release.git.as_deref(), Some(DEFAULT_INIT_GIT));
        assert_eq!(release.rev.as_deref(), Some("v0.2.0"));
        assert_eq!(release.package.as_deref(), Some("crazy-init"));
        assert_eq!(init_source(&Source::default(), None).rev, None);

        let pinned = Source {
            rev: Some("main".to_owned()),
            ..Source::default()
        };
        assert_eq!(
            init_source(&pinned, Some("0.2.0")).rev.as_deref(),
            Some("main")
        );
        let local = Source {
            path: Some("init".into()),
            ..Source::default()
        };
        let local = init_source(&local, Some("0.2.0"));
        assert_eq!((local.git, local.rev), (None, None));
    }

    #[test]
    fn resolves_refs_to_commits() {
        let refs = "1111111111111111111111111111111111111111\tHEAD\n\
                    1111111111111111111111111111111111111111\trefs/heads/main\n\
                    2222222222222222222222222222222222222222\trefs/tags/v0.5.0\n\
                    3333333333333333333333333333333333333333\trefs/tags/v0.5.0^{}\n\
                    4444444444444444444444444444444444444444\trefs/tags/v0.4.0\n";
        let commit = |rev| commit_of(refs, rev);
        assert_eq!(
            commit(None).as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        assert_eq!(
            commit(Some("main")).as_deref(),
            Some("1111111111111111111111111111111111111111")
        );
        // Annotated tags resolve to their commit, lightweight tags to themselves.
        assert_eq!(
            commit(Some("v0.5.0")).as_deref(),
            Some("3333333333333333333333333333333333333333")
        );
        assert_eq!(
            commit(Some("v0.4.0")).as_deref(),
            Some("4444444444444444444444444444444444444444")
        );
        assert_eq!(commit(Some("1234abc")), None);
        let sha = "5555555555555555555555555555555555555555";
        assert_eq!(resolve_commit("unused", Some(sha)).as_deref(), Some(sha));
    }

    #[test]
    fn resolves_refs_of_a_local_repository() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&["tag", "-a", "-m", "v1", "v1"]);
        let commit = git(&["rev-parse", "HEAD"]);
        let url = format!("file://{}", dir.path().display());
        assert_eq!(resolve_commit(&url, None), Some(commit.clone()));
        assert_eq!(resolve_commit(&url, Some("v1")), Some(commit.clone()));
        assert_eq!(resolve_commit(&url, Some("main")), Some(commit));
        assert_eq!(resolve_commit(&url, Some("nope")), None);
    }

    #[test]
    fn init_reports_the_release_only_at_its_tag() {
        let release = init_source(&Source::default(), Some("0.2.0"));
        assert_eq!(init_version(&release, Some("0.2.0")), Some("0.2.0"));
        assert_eq!(init_version(&release, None), None);
        let pinned = init_source(
            &Source {
                rev: Some("main".to_owned()),
                ..Source::default()
            },
            Some("0.2.0"),
        );
        assert_eq!(init_version(&pinned, Some("0.2.0")), None);
    }
}
