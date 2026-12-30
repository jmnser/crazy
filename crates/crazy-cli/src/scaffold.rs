//! `crazy new`: creates an appliance directory with an example service.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use crazy_core::board::Board;

/// Creates `dir` with `crazy.toml`, `.gitignore` and the `hello` example service.
pub(crate) fn create(dir: &Path, board: Board, hostname: &str) -> Result<()> {
    if dir.join("crazy.toml").exists() {
        bail!("{} already has a crazy.toml", dir.display());
    }
    fs::create_dir_all(dir.join("services/hello/src"))
        .with_context(|| format!("create {}", dir.display()))?;
    let write = |rel: &str, text: &str| {
        let path = dir.join(rel);
        fs::write(&path, text).with_context(|| format!("write {}", path.display()))
    };
    write("crazy.toml", &crazy_toml(board, hostname))?;
    write(".gitignore", "/.crazy/\n/*.img\n/services/*/target/\n")?;
    write("services/hello/Cargo.toml", HELLO_CARGO)?;
    write("services/hello/src/main.rs", HELLO_MAIN)?;
    Ok(())
}

/// Finds a kernel of the host to boot QEMU images with, as on Arch-based distributions.
fn host_kernel() -> Option<(PathBuf, PathBuf)> {
    let mut dirs: Vec<_> = fs::read_dir("/usr/lib/modules")
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs.into_iter()
        .rev()
        .find(|d| fs::File::open(d.join("vmlinuz")).is_ok() && d.join("modules.dep").is_file())
        .map(|d| (d.join("vmlinuz"), d))
}

fn crazy_toml(board: Board, hostname: &str) -> String {
    let kernel = match board {
        Board::QemuX86_64 => {
            let (image, modules) = host_kernel().map_or_else(
                || {
                    (
                        "kernel/vmlinuz".to_owned(),
                        "kernel/modules/<release>".to_owned(),
                    )
                },
                |(i, m)| (i.display().to_string(), m.display().to_string()),
            );
            format!(
                "[kernel]\n\
                 image = \"{image}\"\n\
                 modules_dir = \"{modules}\"\n\
                 # Drivers a distribution kernel builds as modules. Missing ones are skipped.\n\
                 modules = [\"virtio_net\", \"vfat\", \"nls_cp437\", \"nls_iso8859_1\", \"ext4\", \"i6300esb\"]\n"
            )
        }
        Board::QemuAarch64 => "[kernel]\nimage = \"kernel/Image\"\n".to_owned(),
        Board::Pi3 | Board::Pi4 | Board::Pi5 => "[kernel]\n\
             # See docs/kernel.md for where to get these.\n\
             image = \"firmware/boot/kernel8.img\"\n\
             firmware_dir = \"firmware/boot\"\n\
             # Extra lines for config.txt, for example to limit memory like a Pi Zero 2 W:\n\
             # config_txt = \"total_mem=512\"\n"
            .to_owned(),
    };
    format!(
        "# crazyOS appliance. Reference: docs/configuration.md\n\
         hostname = \"{hostname}\"\n\
         board = \"{board}\"\n\
         \n\
         [image]\n\
         size = \"1G\"\n\
         \n\
         {kernel}\
         \n\
         [[service]]\n\
         name = \"hello\"\n\
         path = \"services/hello\"\n\
         args = [\"--port\", \"8081\"]\n\
         wait_for_network = true\n"
    )
}

const HELLO_CARGO: &str = r#"[package]
name = "hello"
version = "0.1.0"
edition = "2024"

# Keeps the service out of any Cargo workspace the appliance directory is in.
[workspace]

[dependencies]

[profile.release]
lto = true
strip = true
"#;

const HELLO_MAIN: &str = r#"//! Example crazyOS service: answers HTTP requests with a greeting and the request count.

use std::io::{Read, Write};
use std::net::TcpListener;

fn main() -> std::io::Result<()> {
    let port = std::env::args()
        .skip_while(|a| a != "--port")
        .nth(1)
        .unwrap_or_else(|| "8081".to_owned());
    let listener = TcpListener::bind(("0.0.0.0", port.parse().unwrap_or(8081)))?;
    println!("listening on port {port}");
    for (count, stream) in listener.incoming().enumerate() {
        let mut stream = stream?;
        let mut buf = [0u8; 1024];
        let _ = stream.read(&mut buf)?;
        let body = format!("hello from crazyOS, request {}\n", count + 1);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )?;
    }
    Ok(())
}
"#;
