# rust-template

GitHub template for new Rust repositories. It sets up a Cargo workspace with a strict, central lint
policy and a CI pipeline that enforces it.

## Use it

```sh
gh repo create <name> --template jmnser/rust-template --public --clone
```

Then rename `crates/example`, set `rust-version` and the license in `Cargo.toml`, and update the
copyright holder and year in `LICENSE-MIT`.

## What it enforces

| Check | Tool | Config |
|-------|------|--------|
| Formatting | `rustfmt` | [`rustfmt.toml`](rustfmt.toml) |
| Lints (`all`, `pedantic`, `cargo`, selected restriction lints) | Clippy | [`Cargo.toml`](Cargo.toml) `[workspace.lints]`, [`clippy.toml`](clippy.toml) |
| Tests | `cargo-nextest`, doctests | — |
| Docs build without warnings | `rustdoc` | — |
| Advisories, licenses, banned crates, sources | `cargo-deny` | [`deny.toml`](deny.toml) |
| Unused dependencies | `cargo-machete` | — |
| Spelling | `typos` | — |
| Toolchain pin | `rustup` | [`rust-toolchain.toml`](rust-toolchain.toml) |

CI runs every check on pull requests and on `main`, with warnings denied. A weekly scheduled run re-checks advisories. Actions are
pinned by commit SHA, and Dependabot updates them, the toolchain pin and the Cargo dependencies
weekly.

## Run the checks locally

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo nextest run --workspace --all-features --locked
cargo test --workspace --doc --locked
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked
cargo deny check
cargo machete
typos
```

## Conventions

* Lint levels live only in `[workspace.lints]`. Each crate opts in with `[lints] workspace = true`.
  Prefer `#[expect]` over `#[allow]` in code, and give each a `reason` (Clippy enforces the
  `reason`).
* Libraries return typed errors (`thiserror`). Binaries use `anyhow` at the top level.
* `unsafe` is denied by default. A module that needs it starts with
  `#![expect(unsafe_code, reason = "...")]`, and each block carries a `// SAFETY:` comment.
* `Cargo.lock` is committed, and CI builds with `--locked`.
* Commits follow [Conventional Commits](https://www.conventionalcommits.org/).
