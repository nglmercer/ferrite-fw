//! Portable lock activation without registry metadata.
use crate::Lockfile;
use ferrite_core::{FerriteError, Result};
use std::collections::{BTreeMap, BTreeSet};
#[cfg(target_os = "linux")]
use std::path::Path;
/// npm's target names; explicit values permit deterministic cross-platform replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallPlatform {
    pub os: String,
    pub cpu: String,
    pub libc: Option<String>,
}
impl InstallPlatform {
    pub fn current() -> Self {
        Self {
            os: match std::env::consts::OS {
                "macos" => "darwin",
                "windows" => "win32",
                value => value,
            }
            .into(),
            cpu: match std::env::consts::ARCH {
                "x86_64" => "x64",
                "aarch64" => "arm64",
                "x86" => "ia32",
                value => value,
            }
            .into(),
            libc: if cfg!(target_os = "linux") {
                Some(host_linux_libc().into())
            } else {
                None
            },
        }
    }
}

#[cfg(target_os = "linux")]
fn host_linux_libc() -> &'static str {
    for executable in ["/bin/sh", "/usr/bin/env", "/bin/bash"] {
        if let Some(libc) = read_elf_head(executable)
            .ok()
            .as_deref()
            .and_then(elf_interpreter)
            .and_then(libc_from_interpreter)
        {
            return libc;
        }
    }
    for directory in ["/bin", "/usr/bin", "/sbin", "/usr/sbin"] {
        if let Some(libc) = libc_from_executables_in(directory) {
            return libc;
        }
    }
    if let Some(libc) = libc_from_os_release().or_else(libc_from_installed_loader) {
        return libc;
    }
    if cfg!(target_env = "musl") {
        "musl"
    } else {
        "glibc"
    }
}

#[cfg(target_os = "linux")]
fn read_elf_head(path: impl AsRef<Path>) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(64 * 1024)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(target_os = "linux")]
fn libc_from_executables_in(directory: impl AsRef<Path>) -> Option<&'static str> {
    let mut entries = std::fs::read_dir(directory)
        .ok()?
        .filter_map(std::result::Result::ok)
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries.into_iter().take(512) {
        if let Some(libc) = read_elf_head(entry.path())
            .ok()
            .as_deref()
            .and_then(elf_interpreter)
            .and_then(libc_from_interpreter)
        {
            return Some(libc);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn libc_from_os_release() -> Option<&'static str> {
    for path in ["/etc/os-release", "/usr/lib/os-release"] {
        if let Ok(contents) = std::fs::read_to_string(path) {
            if let Some(libc) = libc_from_os_release_contents(&contents) {
                return Some(libc);
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn libc_from_os_release_contents(contents: &str) -> Option<&'static str> {
    let mut identifiers = String::new();
    for line in contents.lines() {
        if let Some((key, value)) = line.split_once('=') {
            if matches!(key, "ID" | "ID_LIKE") {
                identifiers.push(' ');
                identifiers.push_str(&value.trim_matches('"').to_ascii_lowercase());
            }
        }
    }
    let identifiers = identifiers.split_whitespace().collect::<Vec<_>>();
    if identifiers
        .iter()
        .any(|id| matches!(*id, "alpine" | "musl"))
    {
        Some("musl")
    } else if identifiers.iter().any(|id| {
        matches!(
            *id,
            "debian"
                | "ubuntu"
                | "fedora"
                | "rhel"
                | "centos"
                | "rocky"
                | "alma"
                | "arch"
                | "suse"
                | "opensuse"
        )
    }) {
        Some("glibc")
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn libc_from_installed_loader() -> Option<&'static str> {
    let glibc_loaders = [
        "/lib64/ld-linux-x86-64.so.2",
        "/lib/ld-linux-x86-64.so.2",
        "/lib/ld-linux.so.2",
        "/lib/ld-linux-aarch64.so.1",
        "/lib/ld-linux-armhf.so.3",
    ];
    let musl_loaders = [
        "/lib/ld-musl-x86_64.so.1",
        "/lib64/ld-musl-x86_64.so.1",
        "/lib/ld-musl-aarch64.so.1",
        "/lib/ld-musl-armhf.so.1",
    ];
    if glibc_loaders.iter().any(|path| Path::new(path).exists()) {
        Some("glibc")
    } else if musl_loaders.iter().any(|path| Path::new(path).exists()) {
        Some("musl")
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn libc_from_interpreter(interpreter: &str) -> Option<&'static str> {
    if interpreter.contains("ld-musl") {
        Some("musl")
    } else if interpreter.contains("ld-linux") {
        Some("glibc")
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn elf_interpreter(bytes: &[u8]) -> Option<&str> {
    if bytes.len() < 20 || &bytes[..4] != b"\x7fELF" {
        return None;
    }
    let little = match bytes[5] {
        1 => true,
        2 => false,
        _ => return None,
    };
    let u16_at = |offset: usize| -> Option<u16> {
        let raw = bytes.get(offset..offset + 2)?;
        Some(if little {
            u16::from_le_bytes([raw[0], raw[1]])
        } else {
            u16::from_be_bytes([raw[0], raw[1]])
        })
    };
    let u32_at = |offset: usize| -> Option<u32> {
        let raw = bytes.get(offset..offset + 4)?;
        Some(if little {
            u32::from_le_bytes(raw.try_into().ok()?)
        } else {
            u32::from_be_bytes(raw.try_into().ok()?)
        })
    };
    let u64_at = |offset: usize| -> Option<u64> {
        let raw = bytes.get(offset..offset + 8)?;
        Some(if little {
            u64::from_le_bytes(raw.try_into().ok()?)
        } else {
            u64::from_be_bytes(raw.try_into().ok()?)
        })
    };
    let (phoff, phentsize, phnum, wide) = match bytes[4] {
        1 => (
            usize::try_from(u32_at(28)?).ok()?,
            u16_at(42)? as usize,
            u16_at(44)? as usize,
            false,
        ),
        2 => (
            usize::try_from(u64_at(32)?).ok()?,
            u16_at(54)? as usize,
            u16_at(56)? as usize,
            true,
        ),
        _ => return None,
    };
    for index in 0..phnum {
        let at = phoff.checked_add(index.checked_mul(phentsize)?)?;
        if u32_at(at)? != 3 {
            continue;
        }
        let (offset, filesz) = if wide {
            (
                usize::try_from(u64_at(at + 8)?).ok()?,
                usize::try_from(u64_at(at + 32)?).ok()?,
            )
        } else {
            (u32_at(at + 4)? as usize, u32_at(at + 16)? as usize)
        };
        let end = offset.checked_add(filesz)?.min(bytes.len());
        let raw = bytes.get(offset..end)?;
        let nul = raw.iter().position(|byte| *byte == 0).unwrap_or(raw.len());
        return std::str::from_utf8(&raw[..nul]).ok();
    }
    None
}

/// Reachable compatible packages and filtered concrete importer/package edges.
#[derive(Debug, Default)]
pub struct ActiveGraph {
    pub packages: BTreeSet<String>,
    pub importers: BTreeMap<String, BTreeMap<String, String>>,
    pub dependencies: BTreeMap<String, BTreeMap<String, String>>,
}
fn matches(list: &Option<Vec<String>>, value: Option<&str>) -> bool {
    let Some(list) = list else {
        return true;
    };
    if list.len() == 1 && list[0] == "any" {
        return true;
    }
    let mut negated = 0;
    let mut matched = false;
    for entry in list {
        if let Some(denied) = entry.strip_prefix('!') {
            negated += 1;
            if Some(denied) == value {
                return false;
            }
        } else {
            matched |= Some(entry.as_str()) == value;
        }
    }
    matched || negated == list.len()
}
impl Lockfile {
    pub fn active_graph(&self, platform: &InstallPlatform) -> Result<ActiveGraph> {
        self.validate()?;
        let mut incompatible: BTreeSet<_> = self
            .package
            .iter()
            .filter(|package| {
                !matches(&package.os, Some(&platform.os))
                    || !matches(&package.cpu, Some(&platform.cpu))
                    || package.libc.is_some()
                        && (platform.libc.is_none()
                            || !matches(&package.libc, platform.libc.as_deref()))
            })
            .map(|package| package.id())
            .collect();
        let packages: BTreeMap<_, _> = self
            .package
            .iter()
            .map(|package| (package.id(), package))
            .collect();
        let mut required_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (id, package) in &packages {
            for (name, target) in &package.dependencies {
                if !package.optional_dependencies.contains(name) {
                    required_by
                        .entry(target.clone())
                        .or_default()
                        .push(id.clone());
                }
            }
        }
        let mut failed: Vec<_> = incompatible.iter().cloned().collect();
        while let Some(id) = failed.pop() {
            for parent in required_by.get(&id).into_iter().flatten() {
                if incompatible.insert(parent.clone()) {
                    failed.push(parent.clone());
                }
            }
        }
        let mut active = ActiveGraph::default();
        let mut pending = Vec::new();
        for (path, importer) in &self.importers {
            let mut edges = BTreeMap::new();
            for (name, id) in &importer.dependencies {
                if incompatible.contains(id) {
                    if importer.optional_dependencies.contains(name) {
                        continue;
                    }
                    return Err(FerriteError::Npm(format!(
                        "required dependency {path} -> {name} is incompatible with {}/{}/{:?}",
                        platform.os, platform.cpu, platform.libc
                    )));
                }
                edges.insert(name.clone(), id.clone());
                pending.push(id.clone());
            }
            active.importers.insert(path.clone(), edges);
        }
        for package in self
            .package
            .iter()
            .filter(|package| package.source == "workspace")
        {
            if incompatible.contains(&package.id()) {
                return Err(FerriteError::Npm(format!(
                    "workspace {} is incompatible with this platform",
                    package.name
                )));
            }
            pending.push(package.id());
        }
        while let Some(id) = pending.pop() {
            if !active.packages.insert(id.clone()) {
                continue;
            }
            let package = packages[&id];
            let edges: BTreeMap<_, _> = package
                .dependencies
                .iter()
                .filter(|(_, target)| !incompatible.contains(*target))
                .map(|(name, target)| (name.clone(), target.clone()))
                .collect();
            pending.extend(edges.values().cloned());
            active.dependencies.insert(id, edges);
        }
        Ok(active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn npm_platform_lists_match_negation_and_single_any_semantics() {
        let list = |values: &[&str]| Some(values.iter().map(|value| value.to_string()).collect());
        assert!(matches(&list(&["any"]), Some("linux")));
        assert!(!matches(&list(&["any", "darwin"]), Some("linux")));
        assert!(matches(&list(&["!darwin"]), Some("linux")));
        assert!(!matches(&list(&["linux", "!linux"]), Some("linux")));
        assert!(matches(&list(&["!any"]), Some("linux")));
    }

    #[cfg(target_os = "linux")]
    fn elf64_with_interpreter(interpreter: &str) -> Vec<u8> {
        let mut bytes = vec![0_u8; 160];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        bytes[5] = 1;
        bytes[32..40].copy_from_slice(&64_u64.to_le_bytes());
        bytes[54..56].copy_from_slice(&56_u16.to_le_bytes());
        bytes[56..58].copy_from_slice(&1_u16.to_le_bytes());
        bytes[64..68].copy_from_slice(&3_u32.to_le_bytes());
        bytes[72..80].copy_from_slice(&128_u64.to_le_bytes());
        bytes[96..104].copy_from_slice(&(interpreter.len() as u64 + 1).to_le_bytes());
        bytes[128..128 + interpreter.len()].copy_from_slice(interpreter.as_bytes());
        bytes
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn os_release_distinguishes_musl_and_glibc_families() {
        assert_eq!(libc_from_os_release_contents("ID=alpine\n"), Some("musl"));
        assert_eq!(
            libc_from_os_release_contents("ID=ubuntu\nID_LIKE=debian\n"),
            Some("glibc")
        );
        assert_eq!(libc_from_os_release_contents("ID=gentoo\n"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_libc_comes_from_system_executable_interpreter() {
        let glibc = elf64_with_interpreter("/lib64/ld-linux-x86-64.so.2");
        assert_eq!(elf_interpreter(&glibc), Some("/lib64/ld-linux-x86-64.so.2"));
        assert_eq!(
            elf_interpreter(&glibc).and_then(libc_from_interpreter),
            Some("glibc")
        );
        let musl = elf64_with_interpreter("/lib/ld-musl-x86_64.so.1");
        assert_eq!(
            elf_interpreter(&musl).and_then(libc_from_interpreter),
            Some("musl")
        );
        let system = std::fs::read("/bin/sh").unwrap();
        assert!(elf_interpreter(&system).is_some());
    }
}
