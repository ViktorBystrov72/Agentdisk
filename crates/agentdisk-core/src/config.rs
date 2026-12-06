//! `config.toml` in the config dir. Everything is optional.
//!
//! ```toml
//! projects = ["C:/Users/me/Projects", "D:/games"]
//! worktree_days = 7
//! build_days = 14
//! max_depth = 6
//! min_free_gb = 20
//! max_worktrees = 20
//! adapters = ["C:/Users/me/agentdisk-adapters"]
//! ```

use crate::adapters::{parse_toml, TVal};
use crate::paths;
use std::path::{Path, PathBuf};
use std::{fs, io};

#[derive(Debug, Clone)]
pub struct Config {
    pub projects: Vec<PathBuf>,
    pub keep: Vec<String>,
    pub worktree_days: u64,
    pub build_days: u64,
    pub max_depth: usize,
    pub min_free_gb: u64,
    pub max_worktrees: usize,
    pub adapters: Vec<PathBuf>,
    pub warnings: Vec<String>,
    /// Why cleanup cannot safely determine the configured keep rules.
    pub keep_error: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            projects: Vec::new(),
            keep: Vec::new(),
            worktree_days: 7,
            build_days: 14,
            max_depth: 6,
            min_free_gb: 20,
            max_worktrees: 20,
            adapters: Vec::new(),
            warnings: Vec::new(),
            keep_error: None,
        }
    }
}

/// Display path and all locations by which a kept folder can be moved.
pub(crate) struct KeepPaths(Result<Vec<(PathBuf, PathNames)>, String>);

struct PathNames {
    names: Vec<PathBuf>,
    // A containing directory would move the link itself, even if later ".."
    // components place the protected target completely outside that directory.
    links: Vec<PathBuf>,
}

fn native_key(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for component in path.components() {
        if component == std::path::Component::ParentDir {
            clean.pop();
        } else {
            clean.push(component.as_os_str());
        }
    }
    #[cfg(windows)]
    let clean = paths::plain(&clean);
    if cfg!(any(windows, target_os = "macos")) {
        if let Some(text) = clean.to_str() {
            return PathBuf::from(text.to_lowercase());
        }
    }
    clean
}

// Keep the directory entry as well as its target. Resolving a link in the middle of the
// path can otherwise hide a kept entry from the candidate directory containing that link.
fn path_names(path: &Path) -> io::Result<PathNames> {
    let mut current = std::path::absolute(path)?;
    let mut names = Vec::new();
    let mut links = Vec::new();
    // read_link exposes intermediate hops that canonicalize would collapse in one step.
    // Bound the walk even if a chain cycles or changes while we inspect it.
    for _ in 0..=40 {
        names.push(native_key(&current));
        let mut prefix = PathBuf::new();
        let mut parts = current.components();
        let mut next = None;
        while let Some(component) = parts.next() {
            prefix.push(component.as_os_str());
            // A Windows drive or UNC prefix alone is not a directory entry.
            if !matches!(component, std::path::Component::Normal(_)) {
                continue;
            }
            if fs::symlink_metadata(&prefix)?.is_symlink() {
                let target = fs::read_link(&prefix)?;
                prefix.pop();
                // Canonicalize the containing directory, keeping the entry itself unresolved.
                // This uses the filesystem's spelling for equivalent directory names on APFS.
                let parent = fs::canonicalize(&prefix)?;
                links.push(native_key(&parent.join(component.as_os_str())));
                next = Some(parent.join(target).join(parts.as_path()));
                break;
            }
        }
        match next {
            Some(path) => current = path,
            None => {
                names.push(native_key(&fs::canonicalize(&current)?));
                names.sort();
                names.dedup();
                return Ok(PathNames { names, links });
            }
        }
    }
    Err(io::Error::other("too many symbolic links in keep path"))
}

impl Config {
    pub(crate) fn keep_paths(&self) -> KeepPaths {
        if let Some(error) = &self.keep_error {
            return KeepPaths(Err(error.clone()));
        }
        let mut kept = Vec::new();
        for template in &self.keep {
            if template.trim().is_empty() {
                return KeepPaths(Err("keep entries must contain a path".into()));
            }
            let matches = paths::expand_keep(template).and_then(|paths| {
                for path in paths {
                    kept.push((path.clone(), path_names(&path)?));
                }
                Ok(())
            });
            if let Err(error) = matches {
                return KeepPaths(Err(format!(
                    "cannot inspect keep entry '{template}': {error}"
                )));
            }
        }
        KeepPaths(Ok(kept))
    }
}

impl KeepPaths {
    pub(crate) fn check(&self, candidate: &Path) -> Result<(), String> {
        let entries = self
            .0
            .as_ref()
            .map_err(|reason| format!("cannot verify keep list: {reason}"))?;
        if entries.is_empty() {
            return Ok(());
        }
        let keys = path_names(candidate).map_err(|e| {
            format!(
                "cannot verify keep list for {}: {e}",
                paths::display(candidate)
            )
        })?;
        for (path, kept) in entries {
            if keys.names.iter().any(|key| {
                kept.names
                    .iter()
                    .any(|k| key.starts_with(k) || k.starts_with(key))
                    || kept.links.iter().any(|link| link.starts_with(key))
            }) {
                return Err(format!(
                    "listed under keep in config.toml ({})",
                    paths::display(path)
                ));
            }
        }
        Ok(())
    }
}

pub fn path() -> PathBuf {
    paths::config_dir().join("config.toml")
}

pub fn load() -> Config {
    match fs::read_to_string(path()) {
        Ok(text) => parse_config(&text),
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && matches!(fs::symlink_metadata(path()), Err(ref e) if e.kind() == io::ErrorKind::NotFound) =>
        {
            Config::default()
        }
        Err(e) => {
            let message = format!("config.toml: {e}");
            Config {
                keep_error: Some(message.clone()),
                warnings: vec![message],
                ..Config::default()
            }
        }
    }
}

fn parse_config(text: &str) -> Config {
    let mut c = Config::default();
    match parse_toml(text) {
        Err(e) => {
            let message = format!("config.toml: {e}");
            c.keep_error = Some(message.clone());
            c.warnings.push(message);
        }
        Ok(doc) => {
            for (k, v) in &doc.top {
                let warning_count = c.warnings.len();
                match k.as_str() {
                    "projects" | "adapters" | "keep" => {
                        let folders: Option<Vec<&str>> = match v {
                            TVal::Str(folder) => Some(vec![folder.as_str()]),
                            TVal::Arr(values) => {
                                let folders: Vec<&str> =
                                    values.iter().filter_map(TVal::as_str).collect();
                                let ignored = values.len() - folders.len();
                                if ignored > 0 {
                                    let entries = if ignored == 1 {
                                        "entry that is"
                                    } else {
                                        "entries that are"
                                    };
                                    c.warnings.push(format!("config.toml: {k} must be a list of folders, like [\"path/to/folder\"]; ignored {ignored} {entries} not text"));
                                }
                                Some(folders)
                            }
                            _ => None,
                        };
                        match folders {
                            Some(folders) if k == "keep" => c.keep = folders.into_iter().map(str::to_string).collect(),
                            Some(folders) if k == "projects" => c.projects = folders.into_iter().map(PathBuf::from).collect(),
                            Some(folders) => c.adapters = folders.into_iter().map(PathBuf::from).collect(),
                            None => c.warnings.push(format!("config.toml: {k} must be a list of folders, like [\"path/to/folder\"]")),
                        }
                    }
                    "worktree_days" => {
                        c.worktree_days = number(v, k, &mut c.warnings).unwrap_or(c.worktree_days)
                    }
                    "build_days" => {
                        c.build_days = number(v, k, &mut c.warnings).unwrap_or(c.build_days)
                    }
                    "min_free_gb" => {
                        c.min_free_gb = number(v, k, &mut c.warnings).unwrap_or(c.min_free_gb)
                    }
                    "max_depth" | "max_worktrees" => {
                        if let Some(n) = number(v, k, &mut c.warnings) {
                            match usize::try_from(n) {
                                Ok(value) if k == "max_depth" => c.max_depth = value,
                                Ok(value) => c.max_worktrees = value,
                                Err(_) => c.warnings.push(format!(
                                    "config.toml: {k} is too large for this platform"
                                )),
                            }
                        }
                    }
                    other => c
                        .warnings
                        .push(format!("config.toml: unknown key '{other}'")),
                }
                if k == "keep" && c.warnings.len() > warning_count {
                    c.keep_error = c.warnings.last().cloned();
                }
            }
            for (section, fields) in &doc.tables {
                for (key, _) in fields {
                    c.warnings.push(format!("config.toml: settings must come before any [section]; '{key}' under [{section}] is ignored"));
                    if key == "keep" {
                        c.keep_error = c.warnings.last().cloned();
                    }
                }
            }
        }
    }
    c
}

fn number(value: &TVal, key: &str, warnings: &mut Vec<String>) -> Option<u64> {
    let number = value.as_int().and_then(|n| u64::try_from(n).ok());
    if number.is_none() {
        let unit = match key {
            "worktree_days" | "build_days" => " of days",
            "min_free_gb" => " of GiB",
            _ => "",
        };
        warnings.push(format!(
            "config.toml: {key} must be a whole number{unit} (0 or more)"
        ));
    }
    number
}

pub const EXAMPLE: &str = r#"# agentdisk config
# Folders that hold your repositories (scanned for worktrees and build folders).
projects = []
# Folders to keep during cleanup. Templates such as "{home}/Projects/*/Library" are supported.
keep = []
# Days without changes before something may be planned for cleanup.
worktree_days = 7
build_days = 14
# How deep to look inside project folders.
max_depth = 6
# Warning limits for the fast check (free space in GiB, total agent worktrees).
min_free_gb = 20
max_worktrees = 20
# Extra folders with adapter .toml files.
adapters = []
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_paths_match_folders_parents_and_children_by_component() {
        let root = paths::canon(&crate::testutil::temp_dir("keep-config"));
        let project = root.join("project");
        let kept = project.join("Library");
        std::fs::create_dir_all(kept.join("nested")).unwrap();
        std::fs::create_dir_all(project.join("Library-old")).unwrap();
        let cfg = Config {
            keep: vec![format!("{}/*/Library", paths::slashed(&root))],
            ..Config::default()
        };
        let matches = cfg.keep_paths();
        let reason = format!(
            "listed under keep in config.toml ({})",
            paths::display(&kept)
        );
        for candidate in [&project, &kept, &kept.join("nested")] {
            assert_eq!(matches.check(candidate), Err(reason.clone()));
        }
        assert!(matches.check(&project.join("Library-old")).is_ok());
        #[cfg(any(windows, target_os = "macos"))]
        assert_eq!(matches.check(&project.join("LIBRARY")), Err(reason));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn valid_config_keeps_all_values_without_warnings() {
        let cfg = parse_config(
            r#"
projects = ["workspace/one", "workspace/two"]
adapters = ["adapters"]
worktree_days = 0
build_days = 3
max_depth = 9
min_free_gb = 0
max_worktrees = 2
"#,
        );
        assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
        assert_eq!(
            cfg.projects,
            vec![
                PathBuf::from("workspace/one"),
                PathBuf::from("workspace/two")
            ]
        );
        assert_eq!(cfg.adapters, vec![PathBuf::from("adapters")]);
        assert_eq!(
            (cfg.worktree_days, cfg.build_days, cfg.max_depth),
            (0, 3, 9)
        );
        assert_eq!((cfg.min_free_gb, cfg.max_worktrees), (0, 2));
        let defaults = parse_config(EXAMPLE);
        assert!(defaults.warnings.is_empty());
        assert!(defaults.projects.is_empty() && defaults.adapters.is_empty());
        assert_eq!(
            (
                defaults.worktree_days,
                defaults.build_days,
                defaults.max_depth
            ),
            (7, 14, 6)
        );
        assert_eq!((defaults.min_free_gb, defaults.max_worktrees), (20, 20));
    }

    #[test]
    fn invalid_config_numbers_warn_and_keep_defaults() {
        for (key, expected) in [
            ("worktree_days", 7),
            ("build_days", 14),
            ("max_depth", 6),
            ("min_free_gb", 20),
            ("max_worktrees", 20),
        ] {
            for value in ["-3", "\"soon\"", "true", "[]"] {
                let cfg = parse_config(&format!("{key} = {value}"));
                assert_eq!(cfg.warnings.len(), 1, "{key} = {value}: {:?}", cfg.warnings);
                assert!(
                    cfg.warnings[0].starts_with(&format!("config.toml: {key} must be ")),
                    "{:?}",
                    cfg.warnings
                );
                let actual = match key {
                    "worktree_days" => cfg.worktree_days,
                    "build_days" => cfg.build_days,
                    "min_free_gb" => cfg.min_free_gb,
                    "max_worktrees" => cfg.max_worktrees as u64,
                    _ => cfg.max_depth as u64,
                };
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn invalid_config_folder_lists_warn_and_keep_defaults() {
        for key in ["projects", "adapters"] {
            for value in ["1", "true"] {
                let cfg = parse_config(&format!("{key} = {value}"));
                assert_eq!(cfg.warnings.len(), 1, "{key} = {value}: {:?}", cfg.warnings);
                assert!(
                    cfg.warnings[0]
                        .starts_with(&format!("config.toml: {key} must be a list of folders")),
                    "{:?}",
                    cfg.warnings
                );
                assert!(cfg.projects.is_empty() && cfg.adapters.is_empty());
            }
        }
    }

    #[test]
    fn config_folder_strings_remain_supported() {
        for key in ["projects", "adapters"] {
            let cfg = parse_config(&format!("{key} = \"workspace\""));
            assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
            let folders = if key == "projects" {
                cfg.projects
            } else {
                cfg.adapters
            };
            assert_eq!(folders, vec![PathBuf::from("workspace")]);
        }
    }

    #[test]
    fn config_mixed_folder_lists_keep_text_entries_and_warn() {
        for key in ["projects", "adapters"] {
            for (value, paths, ignored) in [
                (r#"["first", 5, "second"]"#, vec!["first", "second"], 1),
                (
                    r#"["first", true, [], "second"]"#,
                    vec!["first", "second"],
                    2,
                ),
                ("[1, true]", vec![], 2),
            ] {
                let cfg = parse_config(&format!("{key} = {value}"));
                let folders = if key == "projects" {
                    cfg.projects
                } else {
                    cfg.adapters
                };
                assert_eq!(
                    folders,
                    paths.into_iter().map(PathBuf::from).collect::<Vec<_>>()
                );
                assert_eq!(cfg.warnings.len(), 1);
                assert!(cfg.warnings[0].contains(key), "{:?}", cfg.warnings);
                assert!(
                    cfg.warnings[0].contains(&format!("ignored {ignored} ")),
                    "{:?}",
                    cfg.warnings
                );
            }
        }
    }

    #[test]
    fn config_table_keys_warn_without_overriding_top_level_values() {
        let cfg = parse_config("worktree_days = 2\n[defaults]\nworktree_days = 1\nunknown = true\n[[extra]]\nbuild_days = 0\n");
        assert_eq!(cfg.worktree_days, 2);
        assert_eq!(cfg.build_days, 14);
        assert_eq!(cfg.warnings, vec![
            "config.toml: settings must come before any [section]; 'worktree_days' under [defaults] is ignored",
            "config.toml: settings must come before any [section]; 'unknown' under [defaults] is ignored",
            "config.toml: settings must come before any [section]; 'build_days' under [extra] is ignored",
        ]);
    }

    #[test]
    fn existing_config_parse_and_unknown_key_warnings_remain() {
        let cfg = parse_config("unknown = true");
        assert_eq!(cfg.warnings, vec!["config.toml: unknown key 'unknown'"]);
        let cfg = parse_config("max_depth = 2.5");
        assert_eq!(cfg.warnings.len(), 1);
        assert!(cfg.warnings[0].starts_with("config.toml: line 1: "));
        assert_eq!(cfg.max_depth, 6);
    }
}
