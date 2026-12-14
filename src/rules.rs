use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::checked_file;
use crate::discovery::{self, Kind};
use crate::windows::{self, Folder, Location, Stamp, Volume};

pub const RULES_TEXT: &str = include_str!("../rules/windows.toml");
const TICKS_PER_SECOND: u64 = 10_000_000;
const WINDOWS_UNIX_OFFSET: u64 = 11_644_473_600;
const SEVEN_DAYS: u64 = 7 * 24 * 60 * 60 * TICKS_PER_SECOND;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Usage,
    OldTemp,
    CacheFiles,
    Installers,
}

impl Action {
    pub fn can_delete(self) -> bool {
        matches!(self, Self::OldTemp | Self::CacheFiles)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    ChromiumDiskCache,
    ChromiumCodeCache,
    CrxCache,
    FirefoxCache2,
    NpmCacache,
    PipCache,
    CrashDumps,
    Thumbcache,
}

impl Layout {
    pub fn kind(self) -> Kind {
        match self {
            Self::ChromiumDiskCache => Kind::BrowserCache,
            Self::ChromiumCodeCache => Kind::BrowserCodeCache,
            Self::CrxCache => Kind::BrowserComponentCache,
            Self::FirefoxCache2 => Kind::FirefoxCache,
            Self::NpmCacache => Kind::NpmCache,
            Self::PipCache => Kind::PipCache,
            Self::CrashDumps => Kind::CrashDumps,
            Self::Thumbcache => Kind::Thumbnails,
        }
    }

    pub fn recursive(self) -> bool {
        matches!(
            self,
            Self::ChromiumDiskCache
                | Self::ChromiumCodeCache
                | Self::FirefoxCache2
                | Self::NpmCacache
                | Self::PipCache
        )
    }

    pub fn verify_root(self, root: &Location, volumes: &[Volume]) -> bool {
        match self {
            Self::ChromiumDiskCache => discovery::cache_layout(root) == Some(Kind::BrowserCache),
            Self::ChromiumCodeCache => {
                discovery::cache_layout(root) == Some(Kind::BrowserCodeCache)
            }
            Self::CrxCache => {
                let Some(name) = root.relative.file_name().and_then(OsStr::to_str) else {
                    return false;
                };
                if !name.eq_ignore_ascii_case("component_crx_cache") {
                    return false;
                }
                let Some(parent) = root.relative.parent() else {
                    return false;
                };
                let parent_dir = Path::new(&root.volume).join(parent);
                discovery::layout_marker(&parent_dir, "Local State", false)
            }
            Self::FirefoxCache2 => discovery::cache_layout(root) == Some(Kind::FirefoxCache),
            Self::NpmCacache => discovery::cache_layout(root) == Some(Kind::NpmCache),
            Self::PipCache => {
                let Some(name) = root.relative.file_name().and_then(OsStr::to_str) else {
                    return false;
                };
                if !["http-v2", "http", "wheels"]
                    .iter()
                    .any(|expected| name.eq_ignore_ascii_case(expected))
                {
                    return false;
                }
                let Some(parent) = root.relative.parent() else {
                    return false;
                };
                let Some(parent_name) = parent.file_name().and_then(OsStr::to_str) else {
                    return false;
                };
                if !parent_name.eq_ignore_ascii_case("Cache") {
                    return false;
                }
                let Some(grandparent) = parent.parent() else {
                    return false;
                };
                grandparent
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case("pip"))
            }
            Self::CrashDumps => {
                known_location_matches(root, Folder::LocalAppData, Path::new("CrashDumps"), volumes)
            }
            Self::Thumbcache => known_location_matches(
                root,
                Folder::LocalAppData,
                Path::new("Microsoft/Windows/Explorer"),
                volumes,
            ),
        }
    }

    pub fn running_block_reason(self, root: &Location) -> Option<&'static str> {
        match self {
            Self::ChromiumDiskCache => {
                if has_ancestor_lockfile(root, 4) {
                    return Some("app_running");
                }
                let native = root.native();
                if ["index", "data_0", "data_1", "data_2", "data_3"]
                    .into_iter()
                    .any(|name| checked_file::path_is_busy(&native.join(name)))
                {
                    return Some("app_running");
                }
                None
            }
            Self::ChromiumCodeCache => has_ancestor_lockfile(root, 3).then_some("app_running"),
            Self::CrxCache => has_ancestor_lockfile(root, 1).then_some("app_running"),
            Self::FirefoxCache2 => match windows::process_running("firefox.exe") {
                Ok(true) => Some("firefox_running"),
                Err(_) => Some("firefox_process_state_unavailable"),
                Ok(false) => None,
            },
            Self::NpmCacache | Self::PipCache | Self::CrashDumps => None,
            Self::Thumbcache => checked_file::path_is_busy(&root.native().join("thumbcache_idx.db"))
                .then_some("in_use_by_explorer"),
        }
    }

    pub fn matches_file(self, file: &Path) -> bool {
        match self {
            Self::ChromiumDiskCache
            | Self::ChromiumCodeCache
            | Self::FirefoxCache2
            | Self::NpmCacache
            | Self::PipCache => true,
            Self::CrxCache => file
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| {
                    name.eq_ignore_ascii_case("metadata.json")
                        || (name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
                }),
            Self::CrashDumps => file
                .extension()
                .and_then(OsStr::to_str)
                .is_some_and(|ext| ext.eq_ignore_ascii_case("dmp")),
            Self::Thumbcache => {
                let is_db = file
                    .extension()
                    .and_then(OsStr::to_str)
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("db"));
                let is_thumbcache = file
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| {
                        name.len() > "thumbcache_".len()
                            && name[.."thumbcache_".len()].eq_ignore_ascii_case("thumbcache_")
                    });
                is_db && is_thumbcache
            }
        }
    }
}

fn known_location_matches(
    root: &Location,
    folder: Folder,
    subpath: &Path,
    volumes: &[Volume],
) -> bool {
    let Ok(base) = folder.known() else {
        return false;
    };
    let Some(expected) = windows::locate(&base.join(subpath), volumes) else {
        return false;
    };
    root.volume == expected.volume
        && windows::relative_to(&root.relative, &expected.relative)
            .is_some_and(|suffix| suffix.as_os_str().is_empty())
}

fn has_ancestor_lockfile(root: &Location, max_levels: usize) -> bool {
    let mut current = root.relative.as_path();
    for _ in 0..max_levels {
        let Some(parent) = current.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        let lockfile = Path::new(&root.volume).join(parent).join("lockfile");
        if fs::symlink_metadata(&lockfile).is_ok() {
            return true;
        }
        current = parent;
    }
    false
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub label: String,
    pub anchor: Folder,
    #[serde(default)]
    pub path: PathBuf,
    #[serde(default)]
    pub profiles: bool,
    pub layout: Option<Layout>,
    pub action: Action,
    pub note: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bundle {
    rules: Vec<Rule>,
}

pub fn load() -> Result<Vec<Rule>> {
    parse(RULES_TEXT)
}

pub fn parse(text: &str) -> Result<Vec<Rule>> {
    let bundle: Bundle = toml::from_str(text)?;
    let mut ids = HashSet::new();
    for rule in &bundle.rules {
        ensure!(
            windows::valid_relative(&rule.path),
            "invalid rule path: {}",
            rule.id
        );
        ensure!(ids.insert(&rule.id), "duplicate rule: {}", rule.id);
        let is_discovered = matches!(rule.anchor, Folder::Discovered);
        ensure!(
            is_discovered == rule.layout.is_some()
                && is_discovered == (rule.action == Action::CacheFiles),
            "discovered rules require layout and cache_files action: {}",
            rule.id
        );
        if is_discovered {
            ensure!(
                rule.path.as_os_str().is_empty() && !rule.profiles,
                "discovered rule must not specify a fixed path or profiles: {}",
                rule.id
            );
        }
        if rule.action == Action::OldTemp {
            ensure!(
                matches!(rule.anchor, Folder::LocalAppData)
                    && rule.path == Path::new("Temp")
                    && !rule.profiles,
                "temporary file rule must use the current user's LocalAppData Temp"
            );
        }
    }
    Ok(bundle.rules)
}

fn profile_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    name == "Default"
        || name
            .strip_prefix("Profile ")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit()))
}

impl Rule {
    pub fn recursive(&self) -> bool {
        match self.action {
            Action::Usage => true,
            Action::CacheFiles => self.layout.is_some_and(Layout::recursive),
            Action::OldTemp | Action::Installers => false,
        }
    }

    pub fn locations(
        &self,
        volumes: &[Volume],
        selected: &HashSet<String>,
    ) -> io::Result<Vec<Location>> {
        if matches!(self.anchor, Folder::Discovered) {
            return Ok(Vec::new());
        }
        if matches!(self.anchor, Folder::VolumeRoot) {
            return Ok(volumes
                .iter()
                .filter(|volume| selected.is_empty() || selected.contains(&volume.id))
                .map(|volume| Location {
                    volume: volume.id.clone(),
                    relative: self.path.clone(),
                })
                .collect());
        }
        let absolute = self.anchor.known()?.join(&self.path);
        let base = windows::locate(&absolute, volumes).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "root is outside mounted local volumes",
            )
        })?;
        if !selected.is_empty() && !selected.contains(&base.volume) {
            return Ok(Vec::new());
        }
        if !self.profiles {
            return Ok(vec![base]);
        }
        windows::check_directory(&base)?;
        let mut locations = Vec::new();
        for entry in fs::read_dir(base.native())? {
            let entry = entry?;
            if profile_name(&entry.file_name()) {
                locations.push(
                    base.child(entry.file_name())
                        .child("Cache")
                        .child("Cache_Data"),
                );
            }
        }
        locations.sort_by(|a, b| a.relative.cmp(&b.relative));
        Ok(locations)
    }

    pub fn matches(&self, file: &Path, stamp: Stamp, now: u64) -> bool {
        let extension = file.extension().and_then(OsStr::to_str).unwrap_or_default();
        let ordinary = stamp.attributes
            & (windows::PROTECTED_FILE | windows::SKIP_ATTRIBUTES | windows::DIRECTORY)
            == 0;
        match self.action {
            Action::Usage => true,
            Action::Installers => ["exe", "msi", "msix", "appx", "msixbundle", "appxbundle"]
                .iter()
                .any(|ending| extension.eq_ignore_ascii_case(ending)),
            Action::OldTemp => extension.eq_ignore_ascii_case("tmp") && ordinary && old(stamp, now),
            Action::CacheFiles => {
                ordinary
                    && self
                        .layout
                        .is_some_and(|layout| layout.matches_file(file))
            }
        }
    }

    pub fn running_block_reason(&self, root: &Location) -> Option<&'static str> {
        self.layout?.running_block_reason(root)
    }

    pub fn block_reason(&self, root: &Location, volumes: &[Volume]) -> Option<String> {
        if !self.action.can_delete() {
            return None;
        }
        if !volumes
            .iter()
            .any(|v| v.id == root.volume && v.filesystem.as_deref() == Some("NTFS"))
        {
            return Some("filesystem_not_verified".into());
        }
        if let Some(layout) = self.layout {
            if !layout.verify_root(root, volumes) {
                return Some("cache_layout_not_verified".into());
            }
            if let Some(reason) = layout.running_block_reason(root) {
                return Some(reason.into());
            }
        }
        None
    }
}

pub fn old(stamp: Stamp, now: u64) -> bool {
    let cutoff = now.saturating_sub(SEVEN_DAYS);
    stamp.created != 0 && stamp.modified != 0 && stamp.created <= cutoff && stamp.modified <= cutoff
}

pub fn windows_time_now() -> u64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (duration.as_secs() + WINDOWS_UNIX_OFFSET) * TICKS_PER_SECOND
        + u64::from(duration.subsec_nanos()) / 100
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_rejects_mismatched_discovered_and_fixed_anchor_layouts() {
        let loaded = load().unwrap();
        assert_eq!(
            loaded
                .iter()
                .filter(|rule| matches!(rule.anchor, Folder::Discovered))
                .count(),
            8
        );

        let discovered_without_layout = r#"
[[rules]]
id = "bad.discovered"
label = "Bad"
anchor = "discovered"
action = "cache_files"
note = "missing layout"
"#;
        assert!(parse(discovered_without_layout).is_err());

        let discovered_wrong_action = r#"
[[rules]]
id = "bad.discovered_action"
label = "Bad"
anchor = "discovered"
layout = "npm_cacache"
action = "usage"
note = "wrong action"
"#;
        assert!(parse(discovered_wrong_action).is_err());

        let fixed_with_layout = r#"
[[rules]]
id = "bad.fixed_layout"
label = "Bad"
anchor = "local_app_data"
path = "Temp"
layout = "crash_dumps"
action = "old_temp"
note = "fixed anchor must not have layout"
"#;
        assert!(parse(fixed_with_layout).is_err());

        let fixed_with_cache_files = r#"
[[rules]]
id = "bad.fixed_action"
label = "Bad"
anchor = "local_app_data"
path = "CrashDumps"
action = "cache_files"
note = "fixed anchor must not use cache_files"
"#;
        assert!(parse(fixed_with_cache_files).is_err());
    }
}
