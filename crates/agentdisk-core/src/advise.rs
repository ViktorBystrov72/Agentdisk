//! `agentdisk advise`: ways to need less space, beyond deleting.
//! Duplicates matter more than compression, so most advice is about sharing
//! one copy of dependencies between worktrees.

use crate::json::Value;
use crate::paths::{self, display};
use crate::scan::Report;
use crate::size::{self, human};
use crate::sys;
use crate::util;
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Advice {
    pub title: String,
    pub detail: String,
    /// Rough bytes this could save (when known).
    pub saving: Option<u64>,
    pub commands: Vec<String>,
}

struct Cache {
    name: &'static str,
    path: PathBuf,
    cleanup: &'static str,
}

fn known_caches() -> Vec<Cache> {
    let h = paths::home();
    let win = cfg!(windows);
    let mac = cfg!(target_os = "macos");
    let local = paths::localappdata();
    let env = |v: &str| {
        std::env::var_os(v)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    vec![
        Cache {
            name: "npm cache",
            path: env("npm_config_cache").unwrap_or_else(|| {
                if win {
                    local.join("npm-cache")
                } else {
                    h.join(".npm")
                }
            }),
            cleanup: "npm cache clean --force",
        },
        Cache {
            name: "pnpm store",
            path: pnpm_store(),
            cleanup: "pnpm store prune",
        },
        Cache {
            name: "uv cache",
            path: uv_cache(),
            cleanup: "uv cache prune",
        },
        Cache {
            name: "pip cache",
            path: env("PIP_CACHE_DIR").unwrap_or_else(|| {
                if win {
                    local.join("pip").join("cache")
                } else if mac {
                    h.join("Library/Caches/pip")
                } else {
                    paths::xdg_cache().join("pip")
                }
            }),
            cleanup: "pip cache purge",
        },
        Cache {
            name: "Cargo registry",
            path: env("CARGO_HOME")
                .unwrap_or_else(|| h.join(".cargo"))
                .join("registry"),
            cleanup: "automatic since Rust 1.88 (unused downloads are removed after 3 months)",
        },
        Cache {
            name: "Go module cache",
            path: env("GOMODCACHE").unwrap_or_else(|| {
                env("GOPATH")
                    .unwrap_or_else(|| h.join("go"))
                    .join("pkg/mod")
            }),
            cleanup: "go clean -modcache",
        },
        Cache {
            name: "Gradle caches",
            path: env("GRADLE_USER_HOME")
                .unwrap_or_else(|| h.join(".gradle"))
                .join("caches"),
            cleanup: "delete ~/.gradle/caches while no Gradle daemon runs (gradle --stop)",
        },
        Cache {
            name: "Maven repository",
            path: h.join(".m2/repository"),
            cleanup: "re-downloads on next build; delete old versions only",
        },
        Cache {
            name: "NuGet packages",
            path: env("NUGET_PACKAGES").unwrap_or_else(|| h.join(".nuget/packages")),
            cleanup: "dotnet nuget locals all --clear",
        },
    ]
}

/// Docker Desktop and WSL virtual disk files that exist on this machine.
pub fn virtual_disks() -> Vec<(PathBuf, u64)> {
    find_virtual_disks(&paths::localappdata(), &paths::home(), std::env::consts::OS)
}

fn find_virtual_disks(
    local: &std::path::Path,
    home: &std::path::Path,
    os: &str,
) -> Vec<(PathBuf, u64)> {
    let mut found: Vec<PathBuf> = Vec::new();
    if os == "windows" {
        for rel in [
            "Docker/wsl/disk/docker_data.vhdx",
            "Docker/wsl/data/ext4.vhdx",
            "Docker/wsl/main/ext4.vhdx",
        ] {
            // Join per component so Windows paths use one kind of separator.
            found.push(rel.split('/').fold(local.to_path_buf(), |p, c| p.join(c)));
        }
        let base = paths::slashed(local);
        found.extend(
            paths::expand(&format!("{base}/Packages/*/LocalState"))
                .into_iter()
                .map(|p| p.join("ext4.vhdx")),
        );
        found.extend(
            paths::expand(&format!("{base}/wsl/*"))
                .into_iter()
                .map(|p| p.join("ext4.vhdx")),
        );
    } else if os == "macos" {
        found.push(home.join("Library/Containers/com.docker.docker/Data/vms/0/data/Docker.raw"));
    }
    found
        .into_iter()
        .filter(|p| p.is_file())
        .map(|p| {
            let b = size::measure(&p, 1).map(|t| t.allocated_bytes).unwrap_or(0);
            (p, b)
        })
        .collect()
}

pub fn pnpm_store() -> PathBuf {
    if let Some(p) = std::env::var_os("PNPM_STORE_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if cfg!(windows) {
        paths::localappdata().join("pnpm").join("store")
    } else if cfg!(target_os = "macos") {
        paths::home().join("Library/pnpm/store")
    } else {
        paths::xdg_data().join("pnpm").join("store")
    }
}

pub fn uv_cache() -> PathBuf {
    if let Some(p) = std::env::var_os("UV_CACHE_DIR").filter(|s| !s.is_empty()) {
        return PathBuf::from(p);
    }
    if cfg!(windows) {
        paths::localappdata().join("uv").join("cache")
    } else {
        paths::xdg_cache().join("uv")
    }
}

pub fn advise(r: &Report) -> Vec<Advice> {
    let mut out = Vec::new();
    let threads = size::default_threads();

    // 0. Big agent history and models: what helps, and what does not.
    out.extend(big_agent_data(r));

    // 1. Identical dependency trees (same folder type + same lockfile).
    let mut groups: BTreeMap<(String, String, u64), Vec<(PathBuf, u64)>> = BTreeMap::new();
    for e in &r.eco {
        if !matches!(
            (e.rule.dir, e.rule.ecosystem),
            ("node_modules" | ".venv" | "venv", _) | ("target", "rust")
        ) {
            continue;
        }
        const LOCKS: &[&str] = &[
            "pnpm-lock.yaml",
            "package-lock.json",
            "yarn.lock",
            "bun.lock",
            "uv.lock",
            "poetry.lock",
            "requirements.txt",
            "Cargo.lock",
        ];
        if let Some((name, hash)) = LOCKS
            .iter()
            .find_map(|n| util::fnv_file(&e.project.join(n)).map(|h| (n.to_string(), h)))
        {
            groups
                .entry((e.rule.dir.to_string(), name, hash))
                .or_default()
                .push((e.path.clone(), e.totals.reclaimable_bytes));
        }
    }
    for ((dir, lock, _), members) in &groups {
        if members.len() < 2 {
            continue;
        }
        let total: u64 = members.iter().map(|m| m.1).sum();
        let largest = members.iter().map(|m| m.1).max().unwrap_or(0);
        let (fix, cmds): (&str, Vec<String>) = match (dir.as_str(), lock.as_str()) {
            ("node_modules", "pnpm-lock.yaml") => (
                "They already use pnpm, but the copies are not shared. Keep the pnpm store on the same drive as the projects so pnpm can hardlink.",
                vec!["pnpm store path   # should be on the same drive as your projects".to_string()],
            ),
            ("node_modules", _) => (
                "Switch these projects to pnpm: one shared store, hardlinked into each worktree.",
                vec!["npm install -g pnpm".into(), "pnpm import   # converts the lockfile".into(), "pnpm install".into()],
            ),
            (".venv" | "venv", _) => (
                "Use uv: it links packages from one cache into every environment.",
                vec!["uv venv".into(), "uv pip sync requirements.txt   # or: uv sync".into()],
            ),
            _ => (
                "Rust build output cannot be shared safely between parallel agents (Cargo locks the folder). Remove stale target folders with cargo-sweep, or seed new worktrees with a copy-on-write clone.",
                vec!["cargo install cargo-sweep".into(), "cargo sweep --time 14".into()],
            ),
        };
        out.push(Advice {
            title: format!("{} copies of {dir} with the same {lock}", members.len()),
            detail: format!("{} in total. {fix}", human(total)),
            saving: Some(total.saturating_sub(largest)),
            commands: cmds,
        });
    }

    // 2. npm / pip without sharing at all.
    let npm_projects = r
        .eco
        .iter()
        .filter(|e| e.rule.dir == "node_modules" && e.project.join("package-lock.json").exists())
        .count();
    if npm_projects >= 3 && !out.iter().any(|a| a.title.contains("node_modules")) {
        out.push(Advice {
            title: format!("{npm_projects} npm projects each keep a full node_modules"),
            detail: "pnpm stores every package once and links it into projects. Savings grow with every worktree.".into(),
            saving: None,
            commands: vec!["npm install -g pnpm".into(), "pnpm import && pnpm install".into()],
        });
    }

    // 3. Caches must be on the same drive as projects, or links become copies.
    let project_vols: Vec<String> = r
        .projects
        .iter()
        .filter_map(|p| sys::volume_of(p))
        .collect();
    for (name, cache) in [("pnpm store", pnpm_store()), ("uv cache", uv_cache())] {
        if !cache.exists() {
            continue;
        }
        if let Some(v) = sys::volume_of(&cache) {
            if !project_vols.is_empty() && project_vols.iter().any(|pv| *pv != v) {
                out.push(Advice {
                    title: format!("{name} is on a different drive than some projects"),
                    detail: format!(
                        "{} lives at {}. Across drives, packages are copied instead of linked, which doubles disk use.",
                        name,
                        display(&cache)
                    ),
                    saving: None,
                    commands: vec![if name == "uv cache" {
                        "set UV_CACHE_DIR to a folder on the projects' drive".into()
                    } else {
                        "pnpm config set store-dir <folder on the projects' drive>".into()
                    }],
                });
            }
        }
    }

    // 4. Big package caches with their own cleanup command.
    for c in known_caches() {
        if !c.path.exists() {
            continue;
        }
        let Ok(t) = size::measure(&c.path, threads) else {
            continue;
        };
        if t.allocated_bytes < 1024 * 1024 * 1024 {
            continue;
        }
        out.push(Advice {
            title: format!("{} uses {}", c.name, human(t.allocated_bytes)),
            detail: format!(
                "Location: {}. Use the tool's own cleanup; it knows what is still needed.",
                display(&c.path)
            ),
            saving: None,
            commands: vec![c.cleanup.to_string()],
        });
    }

    // 5. Stale worktree records.
    let mut prune_repos: Vec<String> = r
        .worktrees
        .iter()
        .filter(|w| w.prunable)
        .filter_map(|w| w.repo.as_ref().map(|p| display(p)))
        .collect();
    prune_repos.sort();
    prune_repos.dedup();
    if !prune_repos.is_empty() {
        out.push(Advice {
            title: format!(
                "{} repo(s) list worktrees whose folder is gone",
                prune_repos.len()
            ),
            detail: "Harmless, but the list grows. git can forget them.".into(),
            saving: None,
            commands: prune_repos
                .iter()
                .map(|r| format!("git -C \"{r}\" worktree prune"))
                .collect(),
        });
    }

    // 6. Agent settings that cap growth.
    let present: Vec<&str> = r
        .agents
        .iter()
        .map(|a| a.adapter.as_str())
        .chain(r.worktrees.iter().map(|w| w.agent.as_str()))
        .collect();
    if present.contains(&"claude-code") {
        out.push(Advice {
            title: "Claude Code: choose how long transcripts are kept".into(),
            detail: "cleanupPeriodDays (default 30) decides when old sessions are deleted. Raise it to keep history, lower it to save space. Back up anything you want to keep first.".into(),
            saving: None,
            commands: vec!["~/.claude/settings.json → \"cleanupPeriodDays\": 30".into()],
        });
    }
    if present.contains(&"cursor") {
        out.push(Advice {
            title: "Cursor: cap worktrees".into(),
            detail: "cursor.worktreeMaxCount (25) and cursor.worktreesGlobalMaxSizeGb (50) limit growth. Cursor's cleanup can also remove worktrees made by other tools.".into(),
            saving: None,
            commands: vec!["Cursor settings → \"cursor.worktreesGlobalMaxSizeGb\": 20".into()],
        });
    }

    // 7a. Virtual disks (Docker Desktop, WSL) grow but never shrink by themselves.
    let disks = virtual_disks();
    let disk_total: u64 = disks.iter().map(|d| d.1).sum();
    if disk_total >= 5 * 1024 * 1024 * 1024 {
        let list: Vec<String> = disks
            .iter()
            .map(|(p, b)| format!("{} ({})", display(p), human(*b)))
            .collect();
        let mut commands = vec![
            "docker system df            # what Docker itself is using".to_string(),
            "docker builder prune        # build cache; safe, rebuilds on demand".to_string(),
        ];
        if cfg!(windows) {
            commands.push("wsl --shutdown".into());
            commands.push(
                "wsl --manage <distro> --set-sparse true   # newer WSL: disk shrinks by itself"
                    .into(),
            );
            commands.push(
                "Optimize-VHD -Path <file.vhdx> -Mode Full # needs the Hyper-V PowerShell module"
                    .into(),
            );
        }
        out.push(Advice {
            title: format!("Virtual disks use {}", human(disk_total)),
            detail: format!(
                "Docker and WSL disks keep their size after you delete things inside them. Clean inside first, then compact the disk. Files: {}",
                list.join(", ")
            ),
            saving: None,
            commands,
        });
    }

    // 7. Copy-on-write and compression, per platform.
    let wt_total: u64 = r.worktrees.iter().map(|w| w.totals.allocated_bytes).sum();
    if cfg!(windows) {
        out.push(Advice {
            title: "Windows: Dev Drive for projects and caches".into(),
            detail: "A Dev Drive (ReFS, at least 50 GB) is faster for builds and supports block cloning, so copied files share space. Put package caches on it too. Measure first; ReFS cloning has had reported data issues with unflushed writes, so only clone from folders that are not being written.".into(),
            saving: None,
            commands: vec!["Settings → System → Storage → Disks & volumes → Create Dev Drive".into()],
        });
    } else if cfg!(target_os = "macos") {
        out.push(Advice {
            title: "macOS: APFS clones".into(),
            detail: "`cp -c` makes copy-on-write clones on APFS: a new worktree's dependency folder can start as a clone and only uses space for changes.".into(),
            saving: None,
            commands: vec!["cp -cR <worktree-a>/node_modules <worktree-b>/".into()],
        });
    } else {
        out.push(Advice {
            title: "Linux: reflinks and compression".into(),
            detail: "On Btrfs or XFS, `cp --reflink=always` makes free copies. Btrfs with compress=zstd:1 saves about 30-40% on code and build output.".into(),
            saving: None,
            commands: vec!["cp -r --reflink=always <src> <dst>".into(), "mount option: compress=zstd:1".into()],
        });
    }
    if wt_total > 0 {
        out.push(Advice {
            title: "Compression is a small lever".into(),
            detail: "Expect 1.3–2x on dev folders and almost nothing on .git, images, audio and video. Use `agentdisk compact` only on folders that are mostly read (SDKs, old projects, engine installs).".into(),
            saving: None,
            commands: vec!["agentdisk compact <folder>".into()],
        });
    }
    out
}

/// File types that are already compressed, or barely compress
/// (archives, media, model weights).
const PACKED: &[&str] = &[
    "zst",
    "gz",
    "tgz",
    "zip",
    "7z",
    "xz",
    "bz2",
    "br",
    "lz4",
    "rar",
    "png",
    "jpg",
    "jpeg",
    "webp",
    "gif",
    "mp4",
    "mkv",
    "mov",
    "webm",
    "mp3",
    "ogg",
    "flac",
    "m4a",
    "gguf",
    "safetensors",
    "pck",
    "ctex",
    "ktx2",
    "basis",
];

/// Byte totals per extension for up to `limit` files under `dir`.
/// Returns (bytes seen, bytes in PACKED types, top extensions by size).
pub fn extension_mix(dir: &std::path::Path, limit: usize) -> (u64, u64, Vec<(String, u64)>) {
    let mut by_ext: BTreeMap<String, u64> = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    let mut files = 0;
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(e.path());
            } else if let Ok(m) = e.metadata() {
                let p = e.path();
                let ext = p
                    .extension()
                    .map(|x| x.to_string_lossy().to_lowercase())
                    .unwrap_or_else(|| "(none)".into());
                *by_ext.entry(ext).or_default() += m.len();
                files += 1;
                if files >= limit {
                    stack.clear();
                    break;
                }
            }
        }
    }
    let total: u64 = by_ext.values().sum();
    let packed: u64 = by_ext
        .iter()
        .filter(|(k, _)| PACKED.contains(&k.as_str()))
        .map(|(_, v)| *v)
        .sum();
    let mut top: Vec<(String, u64)> = by_ext.into_iter().collect();
    top.sort_by_key(|t| std::cmp::Reverse(t.1));
    top.truncate(3);
    (total, packed, top)
}

/// Environment variable an adapter template lets you move the data with,
/// e.g. `{env:CODEX_HOME|home/.codex}/sessions` → `CODEX_HOME`.
fn move_var(template: &str) -> Option<&str> {
    let rest = template.strip_prefix("{env:")?;
    let end = rest.find(['|', '}'])?;
    Some(&rest[..end])
}

const BIG: u64 = 1024 * 1024 * 1024;

fn big_agent_data(r: &Report) -> Vec<Advice> {
    use crate::adapters::Class;
    let mut out = Vec::new();
    let mut items: Vec<&crate::scan::AgentItem> = r
        .agents
        .iter()
        .filter(|a| !a.nested && a.totals.allocated_bytes >= BIG)
        .filter(|a| matches!(a.class, Class::UserData | Class::Model | Class::Download))
        .collect();
    items.sort_by_key(|a| std::cmp::Reverse(a.totals.allocated_bytes));
    for a in items {
        let adapter = r.adapters.iter().find(|x| x.id == a.adapter);
        let entry = adapter.and_then(|x| x.paths.iter().find(|p| p.id == a.what));
        let (seen, packed, top) = extension_mix(&a.path, 20_000);
        let pct = (packed * 100).checked_div(seen).unwrap_or(0);
        let types = top
            .iter()
            .map(|(e, b)| format!(".{e} {}", human(*b)))
            .collect::<Vec<_>>()
            .join(", ");
        let kind = match a.class {
            Class::UserData => "This is your history; agentdisk never removes it.",
            _ => "These are downloads; remove them with the tool itself.",
        };
        let history = a.class == Class::UserData;
        let worth_compacting = history && pct < 70;
        let compress = if !history {
            "Model weights and downloads barely compress.".to_string()
        } else if worth_compacting {
            format!(
                "Only {pct}% is already compressed (types: {types}). If it is rarely written, `agentdisk compact` can shrink it."
            )
        } else {
            format!("{pct}% is already compressed or does not compress (types: {types}), so compression will not help.")
        };
        let mut commands = Vec::new();
        if let Some(c) = adapter.and_then(|x| x.cleanup.as_ref()) {
            commands.push(format!("{c}   # the tool's own cleanup"));
        }
        if worth_compacting {
            commands.push(format!(
                "agentdisk compact \"{}\" --dry-run",
                display(&a.path)
            ));
        }
        if let Some(var) = entry.and_then(|e| move_var(&e.template)) {
            commands.push(format!(
                "close {}, move the folder to a bigger drive, then set {var} to the new location",
                adapter.map(|x| x.name.as_str()).unwrap_or("the tool")
            ));
        }
        out.push(Advice {
            title: format!(
                "{} {} uses {}",
                a.agent,
                a.what,
                human(a.totals.allocated_bytes)
            ),
            detail: format!("{kind} {compress}"),
            saving: None,
            commands,
        });
    }
    out
}

pub fn render(list: &[Advice]) -> String {
    let mut out = String::from("agentdisk advise — ways to need less space\n\n");
    if list.is_empty() {
        out.push_str("No advice: nothing stood out.\n");
    }
    for (i, a) in list.iter().enumerate() {
        out.push_str(&format!("{}. {}", i + 1, a.title));
        if let Some(s) = a.saving.filter(|s| *s > 0) {
            out.push_str(&format!("  (could save ~{})", human(s)));
        }
        out.push('\n');
        out.push_str(&format!("   {}\n", a.detail));
        for c in &a.commands {
            out.push_str(&format!("   $ {c}\n"));
        }
        out.push('\n');
    }
    out.push_str("agentdisk never runs these for you; they are suggestions.\n");
    out
}

pub fn to_json(list: &[Advice]) -> Value {
    Value::Arr(
        list.iter()
            .map(|a| {
                Value::obj(vec![
                    ("schema_version", 1u64.into()),
                    ("title", a.title.as_str().into()),
                    ("detail", a.detail.as_str().into()),
                    ("saving_bytes", a.saving.into()),
                    (
                        "commands",
                        a.commands
                            .iter()
                            .map(|c| Value::from(c.as_str()))
                            .collect::<Vec<_>>()
                            .into(),
                    ),
                ])
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_dir;
    use std::fs;

    #[test]
    fn finds_virtual_disks_per_os() {
        let root = temp_dir("vdisk");
        let local = root.join("AppData/Local");
        fs::create_dir_all(local.join("Docker/wsl/disk")).unwrap();
        fs::write(
            local.join("Docker/wsl/disk/docker_data.vhdx"),
            vec![0u8; 4096],
        )
        .unwrap();
        fs::create_dir_all(local.join("Packages/Ubuntu/LocalState")).unwrap();
        fs::write(
            local.join("Packages/Ubuntu/LocalState/ext4.vhdx"),
            vec![1u8; 4096],
        )
        .unwrap();
        fs::create_dir_all(local.join("Packages/SomeApp/LocalState")).unwrap();
        let mac = root.join("Library/Containers/com.docker.docker/Data/vms/0/data");
        fs::create_dir_all(&mac).unwrap();
        fs::write(mac.join("Docker.raw"), vec![2u8; 4096]).unwrap();

        assert_eq!(find_virtual_disks(&local, &root, "windows").len(), 2);
        assert_eq!(find_virtual_disks(&local, &root, "macos").len(), 1);
        assert!(find_virtual_disks(&local, &root, "linux").is_empty());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn extension_mix_and_move_var() {
        let root = temp_dir("extmix");
        fs::create_dir_all(root.join("2026/10")).unwrap();
        fs::write(root.join("2026/10/a.jsonl.zst"), vec![0u8; 9000]).unwrap();
        fs::write(root.join("2026/10/b.jsonl"), vec![b'x'; 1000]).unwrap();
        let (total, packed, top) = extension_mix(&root, 100);
        assert_eq!((total, packed), (10_000, 9000));
        assert_eq!(top[0].0, "zst");
        assert_eq!(
            move_var("{env:CODEX_HOME|home/.codex}/sessions"),
            Some("CODEX_HOME")
        );
        assert_eq!(move_var("{env:OLLAMA_MODELS}"), Some("OLLAMA_MODELS"));
        assert_eq!(move_var("{home}/.x"), None);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn advises_on_big_compressed_history() {
        let root = temp_dir("bighist");
        fs::write(root.join("r.jsonl.zst"), vec![0u8; 4096]).unwrap();
        let (adapters, _) = crate::adapters::load(&[]);
        let totals = crate::size::Totals {
            allocated_bytes: 3 * BIG,
            ..Default::default()
        };
        let report = Report {
            agents: vec![crate::scan::AgentItem {
                adapter: "codex".into(),
                agent: "OpenAI Codex".into(),
                what: "archived-sessions".into(),
                path: root.clone(),
                class: crate::adapters::Class::UserData,
                documented: false,
                note: None,
                totals,
                nested: false,
            }],
            adapters,
            ..Default::default()
        };
        let list = big_agent_data(&report);
        assert_eq!(list.len(), 1);
        let a = &list[0];
        assert!(
            a.title
                .contains("OpenAI Codex archived-sessions uses 3.00 GiB"),
            "{}",
            a.title
        );
        assert!(
            a.detail.contains("compression will not help"),
            "{}",
            a.detail
        );
        assert!(a.commands.iter().any(|c| c.contains("codex")));
        assert!(a.commands.iter().any(|c| c.contains("CODEX_HOME")));
        assert!(!a.commands.iter().any(|c| c.contains("compact")));

        // Models without extensions (like Ollama blobs) never get compact advice.
        fs::write(root.join("sha256-abc"), vec![1u8; 9000]).unwrap();
        let mut report = report;
        report.agents[0].class = crate::adapters::Class::Model;
        report.agents[0].adapter = "ollama".into();
        report.agents[0].what = "models".into();
        let list = big_agent_data(&report);
        assert!(
            list[0].detail.contains("barely compress"),
            "{}",
            list[0].detail
        );
        assert!(
            !list[0].commands.iter().any(|c| c.contains("compact")),
            "{:?}",
            list[0].commands
        );
        assert!(list[0].commands.iter().any(|c| c.contains("OLLAMA_MODELS")));
        fs::remove_dir_all(&root).unwrap();
    }
}
