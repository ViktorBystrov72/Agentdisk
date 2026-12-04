//! Where things live: agentdisk's own data, and path templates used by
//! adapters such as `{home}/.claude` or `{vscode:Cursor}/globalStorage`.

use std::env;
use std::path::{Path, PathBuf};
use std::{fs, io};

fn env_path(var: &str) -> Option<PathBuf> {
    env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env_path(var)
        .or_else(|| env_path("HOME"))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn mac_support() -> PathBuf {
    home().join("Library").join("Application Support")
}

/// Roaming app data (Windows `%APPDATA%`), config dir elsewhere.
pub fn appdata() -> PathBuf {
    if cfg!(windows) {
        env_path("APPDATA").unwrap_or_else(|| home().join("AppData").join("Roaming"))
    } else if cfg!(target_os = "macos") {
        mac_support()
    } else {
        xdg_config()
    }
}

/// Local app data (Windows `%LOCALAPPDATA%`), data dir elsewhere.
pub fn localappdata() -> PathBuf {
    if cfg!(windows) {
        env_path("LOCALAPPDATA").unwrap_or_else(|| home().join("AppData").join("Local"))
    } else if cfg!(target_os = "macos") {
        mac_support()
    } else {
        xdg_data()
    }
}

pub fn xdg_data() -> PathBuf {
    if cfg!(windows) {
        return localappdata();
    }
    env_path("XDG_DATA_HOME").unwrap_or_else(|| home().join(".local").join("share"))
}

pub fn xdg_config() -> PathBuf {
    if cfg!(windows) {
        return appdata();
    }
    env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home().join(".config"))
}

pub fn xdg_cache() -> PathBuf {
    if cfg!(windows) {
        return localappdata();
    }
    env_path("XDG_CACHE_HOME").unwrap_or_else(|| home().join(".cache"))
}

/// VS Code-fork user dir, e.g. `%APPDATA%\Cursor\User`.
pub fn vscode_user(app: &str) -> PathBuf {
    let base = if cfg!(windows) {
        appdata()
    } else if cfg!(target_os = "macos") {
        mac_support()
    } else {
        xdg_config()
    };
    base.join(app).join("User")
}

/// agentdisk's own data dir (plans, quarantine journals).
/// `AGENTDISK_HOME` overrides it (used by tests).
pub fn data_dir() -> PathBuf {
    if let Some(p) = env_path("AGENTDISK_HOME") {
        return p;
    }
    if cfg!(target_os = "macos") {
        mac_support().join("agentdisk")
    } else {
        localappdata().join("agentdisk")
    }
}

/// agentdisk's config dir (`config.toml`, extra `adapters/`).
pub fn config_dir() -> PathBuf {
    if let Some(p) = env_path("AGENTDISK_HOME") {
        return p;
    }
    if cfg!(target_os = "macos") {
        mac_support().join("agentdisk")
    } else {
        xdg_config().join("agentdisk")
    }
}

/// Expand one placeholder (without braces). `None` = unknown placeholder.
fn placeholder(name: &str) -> Option<PathBuf> {
    if let Some(rest) = name.strip_prefix("env:") {
        let (var, fallback) = rest.split_once('|').unwrap_or((rest, ""));
        if let Some(v) = env_path(var) {
            // Playwright uses "0" for a package-local installation, not a shared cache path.
            if var == "PLAYWRIGHT_BROWSERS_PATH" {
                if v.as_os_str() == "0" {
                    return None;
                }
                let base = env_path("INIT_CWD").unwrap_or_default();
                let absolute = std::path::absolute(base.join(v)).ok()?;
                // Node's path.resolve collapses ".." even when the preceding component is missing.
                let mut resolved = PathBuf::new();
                for part in absolute.components() {
                    match part {
                        std::path::Component::ParentDir => {
                            resolved.pop();
                        }
                        std::path::Component::CurDir => {}
                        other => resolved.push(other.as_os_str()),
                    }
                }
                return Some(resolved);
            }
            return Some(v);
        }
        if fallback.is_empty() {
            return None;
        }
        // Fallback is itself a template like `home/.codex`.
        let mut parts = fallback.split('/');
        let first = parts.next()?;
        let mut p = placeholder(first)?;
        for part in parts {
            p.push(part);
        }
        return Some(p);
    }
    if let Some(app) = name.strip_prefix("vscode:") {
        return Some(vscode_user(app));
    }
    Some(match name {
        "home" => home(),
        "appdata" => appdata(),
        "localappdata" => localappdata(),
        "xdg_data" => xdg_data(),
        "xdg_config" => xdg_config(),
        "xdg_cache" => xdg_cache(),
        _ => return None,
    })
}

/// Expand a template to concrete existing paths. Placeholders are `{...}`;
/// a path segment of exactly `*` matches every child directory.
/// `{repo}` templates are per-repository and expand to nothing here.
pub fn expand(template: &str) -> Vec<PathBuf> {
    expand_from(template, Path::new(""), false).unwrap_or_default()
}

/// Keep templates use the home directory as their stable base and surface access errors.
pub(crate) fn expand_keep(template: &str) -> io::Result<Vec<PathBuf>> {
    let base = home();
    if !base.is_absolute() && !Path::new(template).is_absolute() {
        return Err(io::Error::other(
            "cannot resolve a relative keep path without an absolute home directory",
        ));
    }
    expand_from(template, &base, true)
}

// An absent match is fine. A protection rule must distinguish absence from an unreadable folder.
fn available<T>(result: io::Result<T>, path: &Path, strict: bool) -> io::Result<Option<T>> {
    match result {
        Ok(v) => Ok(Some(v)),
        Err(e) if !strict || e.kind() == io::ErrorKind::NotFound => Ok(None),
        // A file in the middle of a template cannot have matching children.
        Err(_)
            if path
                .ancestors()
                .any(|p| fs::metadata(p).is_ok_and(|m| !m.is_dir())) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn expand_from(template: &str, base: &Path, strict: bool) -> io::Result<Vec<PathBuf>> {
    let mut roots = vec![base.to_path_buf()];
    for (i, seg) in split_segments(template).into_iter().enumerate() {
        if i == 0 && seg.is_empty() {
            roots = vec![PathBuf::from("/")];
            continue;
        }
        if i == 0 && seg.len() == 2 && seg.ends_with(':') {
            roots = vec![PathBuf::from(format!("{seg}\\"))];
            continue;
        }
        if seg.is_empty() {
            continue;
        }
        if seg == "*" {
            let mut next = Vec::new();
            for r in &roots {
                let Some(entries) = available(fs::read_dir(r), r, strict)? else {
                    continue;
                };
                let mut kids = Vec::new();
                for entry in entries {
                    let Some(entry) = available(entry, r, strict)? else {
                        continue;
                    };
                    let Some(ty) = available(entry.file_type(), r, strict)? else {
                        continue;
                    };
                    let path = entry.path();
                    let matches_dir = if strict && ty.is_symlink() {
                        available(fs::metadata(&path), &path, true)?.is_some_and(|m| m.is_dir())
                    } else {
                        ty.is_dir()
                    };
                    if matches_dir {
                        kids.push(path);
                    }
                }
                kids.sort();
                next.extend(kids);
            }
            roots = next;
        } else if let Some(name) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            match placeholder(name) {
                Some(p) if i == 0 => roots = vec![base.join(p)],
                Some(p) => {
                    for r in &mut roots {
                        r.push(&p);
                    }
                }
                None if strict && !name.starts_with("env:") => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("unknown keep placeholder '{{{name}}}'"),
                    ))
                }
                None => return Ok(Vec::new()),
            }
        } else {
            for r in &mut roots {
                r.push(seg);
            }
        }
    }
    if !strict {
        return Ok(roots.into_iter().filter(|p| p.exists()).collect());
    }
    let mut matched = Vec::new();
    for path in roots {
        if available(fs::symlink_metadata(&path), &path, true)?.is_some() {
            matched.push(path);
        }
    }
    Ok(matched)
}

/// Split on `/` but not inside `{...}` placeholders.
fn split_segments(t: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut start) = (0i32, 0usize);
    for (i, c) in t.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            '/' if depth == 0 => {
                out.push(&t[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&t[start..]);
    out
}

/// Path with `/` separators, for matching markers across platforms.
pub fn slashed(p: &Path) -> String {
    display(p).replace('\\', "/")
}

/// Display a path without the Windows verbatim prefix
/// (`\\?\C:\x` → `C:\x`, `\\?\UNC\srv\share` → `\\srv\share`).
pub fn display(p: &Path) -> String {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

/// Same as [`display`] but as a path, for tools like git that do not
/// understand verbatim paths.
pub fn plain(p: &Path) -> PathBuf {
    PathBuf::from(display(p))
}

/// Canonical path when possible, otherwise the input.
pub fn canon(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_dir;

    #[test]
    fn expands_globs_and_drops_missing() {
        let root = temp_dir("expand");
        fs::create_dir_all(root.join("w/repo1/aaa")).unwrap();
        fs::create_dir_all(root.join("w/repo1/bbb")).unwrap();
        fs::create_dir_all(root.join("w/repo2/ccc")).unwrap();
        fs::write(root.join("w/file"), b"x").unwrap();
        let t = format!("{}/w/*/*", slashed(&root));
        let got = expand(&t);
        assert_eq!(got.len(), 3);
        assert!(expand(&format!("{}/nope/*", slashed(&root))).is_empty());
        assert!(expand("{repo}/.claude/worktrees/*").is_empty());
        assert!(expand("{unknown}/x").is_empty());
        assert_eq!(
            split_segments("{env:A|home/.x}/y/*"),
            vec!["{env:A|home/.x}", "y", "*"]
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn env_placeholder_with_fallback() {
        // Unset variable falls back to the home template.
        let p = placeholder("env:AGENTDISK_SURELY_UNSET_VAR|home/.codex").unwrap();
        assert!(p.ends_with(".codex"));
        assert!(placeholder("env:AGENTDISK_SURELY_UNSET_VAR").is_none());
    }

    #[test]
    fn slashed_strips_verbatim_prefix() {
        assert_eq!(slashed(Path::new(r"\\?\C:\a\b")), "C:/a/b");
        assert_eq!(display(Path::new(r"\\?\C:\a")), r"C:\a");
        assert_eq!(display(Path::new(r"\\?\UNC\srv\share\x")), r"\\srv\share\x");
    }
}
