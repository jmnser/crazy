//! Kernel module dependency resolution from `modules.dep`.

use std::collections::{BTreeMap, HashSet};

/// Parsed `modules.dep`: module path to the paths it depends on.
#[derive(Debug, Clone, Default)]
pub struct ModuleDeps {
    deps: BTreeMap<String, Vec<String>>,
}

/// Error for a module that `modules.dep` does not list.
#[derive(Debug, thiserror::Error)]
#[error("kernel module {0:?} not found in modules.dep")]
pub struct UnknownModule(pub String);

impl ModuleDeps {
    /// Parses the contents of `modules.dep`.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let deps = text
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(module, deps)| {
                let deps = deps.split_whitespace().map(str::to_owned).collect();
                (module.trim().to_owned(), deps)
            })
            .collect();
        Self { deps }
    }

    /// Returns the path of module `name`, matching `-` and `_` as the kernel does.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&str> {
        let wanted = normalize(name);
        self.deps
            .keys()
            .find(|path| module_name(path) == wanted)
            .map(String::as_str)
    }

    /// Returns the paths needed to load `names`, each dependency before its users, without
    /// duplicates.
    pub fn resolve<'a>(
        &'a self,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<Vec<&'a str>, UnknownModule> {
        let mut order = Vec::new();
        let mut seen = HashSet::new();
        for name in names {
            let path = self
                .find(name)
                .ok_or_else(|| UnknownModule(name.to_owned()))?;
            self.visit(path, &mut seen, &mut order);
        }
        Ok(order)
    }

    fn visit<'a>(&'a self, path: &'a str, seen: &mut HashSet<&'a str>, order: &mut Vec<&'a str>) {
        if !seen.insert(path) {
            return;
        }
        // `modules.dep` lists the full transitive closure, so visiting each entry once suffices.
        for dep in self.deps.get(path).into_iter().flatten().rev() {
            self.visit(dep, seen, order);
        }
        order.push(path);
    }

    /// Renders `modules.dep` restricted to `paths`, with [`plain_path`] names.
    #[must_use]
    pub fn render_subset(&self, paths: &[&str]) -> String {
        let mut out = String::new();
        for path in paths {
            let deps = self.deps.get(*path).map_or_else(String::new, |d| {
                d.iter()
                    .map(|p| plain_path(p))
                    .collect::<Vec<_>>()
                    .join(" ")
            });
            out.push_str(plain_path(path));
            out.push(':');
            if !deps.is_empty() {
                out.push(' ');
                out.push_str(&deps);
            }
            out.push('\n');
        }
        out
    }
}

/// Returns `path` without a compression suffix: `fat.ko.xz` becomes `fat.ko`. The build tool
/// decompresses modules, because kernels without `CONFIG_MODULE_DECOMPRESS` cannot load
/// compressed ones.
#[must_use]
pub fn plain_path(path: &str) -> &str {
    path.find(".ko.").map_or(path, |i| &path[..i + 3])
}

/// Returns the module name of a path like `kernel/fs/fat/vfat.ko.zst`.
#[must_use]
pub fn module_name(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.split_once(".ko").map_or(file, |(stem, _)| stem);
    normalize(stem)
}

fn normalize(name: &str) -> String {
    name.replace('-', "_")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEP: &str = "\
kernel/fs/fat/vfat.ko.zst: kernel/fs/fat/fat.ko.zst
kernel/fs/fat/fat.ko.zst:
kernel/drivers/net/virtio_net.ko.zst: kernel/drivers/net/net_failover.ko.zst kernel/net/core/failover.ko.zst
kernel/drivers/net/net_failover.ko.zst: kernel/net/core/failover.ko.zst
kernel/net/core/failover.ko.zst:
kernel/fs/nls/nls_iso8859-1.ko.zst:
";

    #[test]
    fn resolves_dependencies_first() {
        let deps = ModuleDeps::parse(DEP);
        let order = deps.resolve(["virtio_net", "vfat", "fat"]).unwrap();
        assert_eq!(
            order,
            [
                "kernel/net/core/failover.ko.zst",
                "kernel/drivers/net/net_failover.ko.zst",
                "kernel/drivers/net/virtio_net.ko.zst",
                "kernel/fs/fat/fat.ko.zst",
                "kernel/fs/fat/vfat.ko.zst",
            ]
        );
    }

    #[test]
    fn matches_dashes_and_underscores() {
        let deps = ModuleDeps::parse(DEP);
        assert_eq!(
            deps.find("nls_iso8859_1"),
            Some("kernel/fs/nls/nls_iso8859-1.ko.zst")
        );
        assert!(deps.resolve(["missing"]).is_err());
    }

    #[test]
    fn renders_subset() {
        let deps = ModuleDeps::parse(DEP);
        let subset = deps.render_subset(&["kernel/fs/fat/fat.ko.zst", "kernel/fs/fat/vfat.ko.zst"]);
        let reparsed = ModuleDeps::parse(&subset);
        assert_eq!(
            reparsed.resolve(["vfat"]).unwrap(),
            ["kernel/fs/fat/fat.ko", "kernel/fs/fat/vfat.ko"]
        );
        assert_eq!(plain_path("a/b.ko"), "a/b.ko");
    }
}
