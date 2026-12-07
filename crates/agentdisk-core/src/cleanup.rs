//! Safe cleanup: `plan` → `apply` → (`restore` | `purge`).
//!
//! - `plan` only writes a plan file. It lists what would move and why, and
//!   everything it skipped and why.
//! - `apply` re-checks every item, then *moves* it into a quarantine folder
//!   (same volume, instant) and records it in a journal. Nothing is deleted.
//! - `restore` moves items back. `purge` deletes quarantined items after a
//!   waiting period.
//!
//! Safety rules (cannot be switched off):
//! - Worktrees: never the main one, never locked, never with uncommitted or
//!   untracked files, never with ignored files that are not build output
//!   (like `.env`), never with commits that are on no branch or tag.
//!   The branch itself is always kept.
//! - Build folders: only with their marker file, only when git-ignored and
//!   holding no tracked files, never while their editor runs.
//! - Agent data: only folders an adapter marks `regenerable`. Transcripts,
//!   checkpoints, memories, settings and models are never planned.
//! - Anything changed after the plan was made is skipped at apply time.

use crate::adapters::{Adapter, Class, Kind, PathEntry};
use crate::config;
use crate::git;
use crate::json::{self, Value};
use crate::paths::{self, display};
use crate::projects;
use crate::scan::{self, Report, ScanOptions, WorktreeItem};
use crate::size::{self, human, Totals};
use crate::sys;
use crate::util::{self, table};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Worktree,
    Build,
    AgentCache,
}

impl ItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ItemKind::Worktree => "worktree",
            ItemKind::Build => "build-folder",
            ItemKind::AgentCache => "agent-cache",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "worktree" => ItemKind::Worktree,
            "build-folder" => ItemKind::Build,
            "agent-cache" => ItemKind::AgentCache,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct PlanItem {
    pub kind: ItemKind,
    pub path: PathBuf,
    pub repo: Option<PathBuf>,
    pub agent: String,
    pub label: String,
    pub reason: String,
    pub bytes: u64,
    pub newest_mtime: u64,
}

#[derive(Debug, Clone)]
pub struct Skipped {
    pub path: PathBuf,
    pub label: String,
    pub reason: String,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub id: String,
    pub created: u64,
    pub items: Vec<PlanItem>,
    pub skipped: Vec<Skipped>,
    pub hints: Vec<String>,
    pub warnings: Vec<String>,
}

impl Plan {
    /// What a human types to confirm `apply`.
    pub fn code(&self) -> String {
        self.id
            .chars()
            .rev()
            .take(6)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }
    /// Items selected by their one-based plan numbers, paired with their original indices.
    pub fn selected_items<'a>(
        &'a self,
        numbers: Option<&'a HashSet<usize>>,
    ) -> impl Iterator<Item = (usize, &'a PlanItem)> + 'a {
        self.items
            .iter()
            .enumerate()
            .filter(move |(index, _)| numbers.is_none_or(|set| set.contains(&(index + 1))))
    }

    /// Moving a selected directory must not carry an excluded item with it.
    pub fn validate_selection(&self, numbers: Option<&HashSet<usize>>) -> Result<(), String> {
        let Some(numbers) = numbers else {
            return Ok(());
        };
        if let Some(n) = numbers.iter().find(|n| !(1..=self.items.len()).contains(n)) {
            return Err(format!(
                "unknown item number {n}: the plan contains {} item(s)",
                self.items.len()
            ));
        }
        if numbers.is_empty() || numbers.len() == self.items.len() {
            return Ok(());
        }
        let path_key = |path: &Path| {
            let path = paths::canon(path);
            #[cfg(windows)]
            let path = paths::plain(&path);
            if cfg!(any(windows, target_os = "macos")) {
                if let Some(text) = path.to_str() {
                    return PathBuf::from(text.to_lowercase());
                }
            }
            path
        };
        let selected: HashMap<PathBuf, usize> = self
            .selected_items(Some(numbers))
            .map(|(index, item)| (path_key(&item.path), index + 1))
            .collect();
        for (index, item) in self.items.iter().enumerate() {
            let number = index + 1;
            if !numbers.contains(&number) {
                let path = path_key(&item.path);
                if let Some(parent) = path.ancestors().find_map(|p| selected.get(p)) {
                    return Err(format!("selecting item {parent} would also move excluded item {number} ({}); include both or leave the parent out", display(&item.path)));
                }
            }
        }
        Ok(())
    }

    pub fn total(&self) -> u64 {
        self.items.iter().map(|i| i.bytes).sum()
    }
}

#[derive(Debug, Clone)]
pub struct PlanOptions {
    pub scan: ScanOptions,
    /// Minimum days without changes before a worktree is planned.
    pub worktree_days: u64,
    /// Minimum days without changes before a build folder is planned.
    pub build_days: u64,
    pub worktrees: bool,
    pub build: bool,
    pub agent_caches: bool,
}

impl Default for PlanOptions {
    fn default() -> Self {
        PlanOptions {
            scan: ScanOptions::default(),
            worktree_days: 7,
            build_days: 14,
            worktrees: true,
            build: true,
            agent_caches: true,
        }
    }
}

/// Ignored entries that may be lost with a worktree: build output only.
fn ignored_is_regenerable(entry: &str) -> bool {
    let e = entry.trim_end_matches('/');
    let last = e.rsplit('/').next().unwrap_or(e);
    if last.ends_with(".log") || last.ends_with(".pyc") || last.ends_with(".tsbuildinfo") {
        return true;
    }
    const EXTRA: &[&str] = &[
        "__pycache__",
        "dist",
        "out",
        "coverage",
        ".cache",
        ".eslintcache",
        ".DS_Store",
        "Thumbs.db",
        ".pnpm-store",
    ];
    e.split('/')
        .any(|c| EXTRA.contains(&c) || projects::RULES.iter().any(|r| r.dir == c))
}

/// Exact name, or a prefix for longer names (`godot` matches
/// `godot_v4.3-stable_win64.exe`).
pub fn process_matches(procs: &[String], name: &str) -> bool {
    let name = name.to_lowercase();
    procs
        .iter()
        .any(|q| *q == name || (name.len() >= 5 && q.starts_with(&name)))
}

fn running_editor(procs: &[String], editor: &str) -> bool {
    procs.iter().any(|p| p.contains(editor))
}

/// Check one worktree. `Ok(reason)` = safe to plan, `Err(reason)` = skip.
pub fn check_worktree(w: &WorktreeItem, now: u64, min_days: u64) -> Result<String, String> {
    if w.orphan {
        return Err("its repository was not found; check it by hand".into());
    }
    if w.prunable {
        return Err("folder is missing; run `git worktree prune` in the repo".into());
    }
    if w.locked {
        return Err("locked (an agent may be using it)".into());
    }
    match w.dirty {
        None => return Err("could not read git status".into()),
        Some(0) => {}
        Some(n) => return Err(format!("{n} uncommitted or untracked file(s)")),
    }
    let idle = w.totals.idle_days(now).unwrap_or(0);
    if idle < min_days {
        return Err(format!(
            "changed {} — needs {min_days}+ days idle",
            util::age(Some(idle))
        ));
    }
    let Some(ignored) = git::ignored_entries(&w.path) else {
        return Err("could not list ignored files".into());
    };
    let risky: Vec<&String> = ignored
        .iter()
        .filter(|e| !ignored_is_regenerable(e))
        .collect();
    if !risky.is_empty() {
        let list: Vec<&str> = risky.iter().take(3).map(|s| s.as_str()).collect();
        return Err(format!(
            "has ignored files that are not build output: {}",
            list.join(", ")
        ));
    }
    let branch_note = match (&w.branch, &w.head, &w.repo) {
        (Some(b), _, _) => format!("branch '{b}' is kept"),
        (None, Some(h), Some(repo)) => {
            if git::reachable(repo, h) {
                "detached, commit is on a branch".to_string()
            } else {
                return Err("detached HEAD with commits on no branch".into());
            }
        }
        _ => return Err("unknown HEAD".into()),
    };
    let users = sys::processes_using(&w.path);
    if !users.is_empty() {
        return Err(format!("in use by {}", users.join(", ")));
    }
    Ok(format!(
        "clean, idle {}, {branch_note}",
        util::age(Some(idle))
    ))
}

pub(crate) fn check_build(
    path: &Path,
    idle: Option<u64>,
    reclaim: u64,
    min_days: u64,
    procs: &[String],
) -> Result<String, String> {
    let Some(rule) = projects::rule_for(path) else {
        return Err("marker file is gone".into());
    };
    let idle = idle.unwrap_or(0);
    if idle < min_days {
        return Err(format!(
            "changed {} — needs {min_days}+ days idle",
            util::age(Some(idle))
        ));
    }
    match git::is_ignored(path) {
        None if rule.ecosystem == "maven" => return Err("not in a git worktree".into()),
        Some(false) => return Err("not ignored by git".into()),
        Some(true) if git::has_tracked(path) => return Err("contains files tracked by git".into()),
        _ => {}
    }
    if let Some(ed) = rule.editor {
        if running_editor(procs, ed) {
            return Err(format!("close the {ed} editor first"));
        }
    }
    if reclaim == 0 {
        return Err("all its files are shared (hardlinks); deleting frees nothing".into());
    }
    let users = sys::processes_using(path);
    if !users.is_empty() {
        return Err(format!("in use by {}", users.join(", ")));
    }
    Ok(format!(
        "{} output, idle {}, rebuild: {}",
        rule.ecosystem,
        util::age(Some(idle)),
        rule.rebuild
    ))
}

fn dir_entries(a: &Adapter) -> impl Iterator<Item = &PathEntry> {
    a.paths
        .iter()
        .filter(|e| e.applies_here() && e.kind == Kind::Dir)
}

pub(crate) fn download_paths(adapters: &[Adapter]) -> Vec<PathBuf> {
    adapters
        .iter()
        .flat_map(dir_entries)
        .filter(|e| e.class == Class::Download)
        .flat_map(|e| paths::expand(&e.template))
        .collect()
}

pub(crate) fn keep_downloads(path: &Path, downloads: &[PathBuf]) -> Result<(), String> {
    fn location_key(path: &Path) -> PathBuf {
        let resolved = paths::canon(path);
        if cfg!(windows) || cfg!(target_os = "macos") {
            if let Some(name) = resolved.to_str() {
                return PathBuf::from(name.to_lowercase());
            }
        }
        resolved
    }

    let candidate = location_key(path);
    for download in downloads {
        // A parent can contain a link to the download rather than the download
        // itself. Resolve each ancestor to keep that link in place as well.
        if candidate.starts_with(location_key(download))
            || download
                .ancestors()
                .any(|p| location_key(p).starts_with(&candidate))
        {
            return Err(format!("overlaps a tool download: {}", display(download)));
        }
    }
    Ok(())
}

fn agent_running(adapter: &Adapter, procs: &[String]) -> bool {
    adapter.processes.iter().any(|p| process_matches(procs, p))
}

/// Check an agent-cache item again right before it moves, with the rules
/// `plan` used: the folder is still a plain folder (not a link) that its
/// adapter lists as regenerable, not inside another agent folder, the agent
/// is not running and no process uses it. `users` lists the processes that
/// use a folder (`sys::processes_using`; tests pass their own).
fn check_agent_cache(
    item: &PlanItem,
    adapters: &[Adapter],
    procs: &[String],
    users: fn(&Path) -> Vec<String>,
) -> Result<(), String> {
    let meta = fs::symlink_metadata(&item.path).map_err(|_| "no longer exists".to_string())?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err("is no longer a plain folder (now a link or a file)".into());
    }
    let adapter = adapters
        .iter()
        .find(|a| a.id == item.agent)
        .ok_or_else(|| format!("agent '{}' is not known; make a new plan", item.agent))?;
    let k = scan::key(&item.path);
    let listed = dir_entries(adapter)
        .filter(|e| e.class == Class::Regenerable)
        .flat_map(|e| paths::expand(&e.template))
        .any(|p| scan::key(&p) == k);
    if !listed {
        return Err(format!(
            "{} no longer lists this folder as regenerable",
            adapter.name
        ));
    }
    let nested = adapters
        .iter()
        .flat_map(dir_entries)
        .flat_map(|e| paths::expand(&e.template))
        .any(|p| k.starts_with(&format!("{}/", scan::key(&p))));
    if nested {
        return Err("inside another agent folder".into());
    }
    if agent_running(adapter, procs) {
        return Err(format!("{} is running", adapter.name));
    }
    let users = users(&paths::canon(&item.path));
    if !users.is_empty() {
        return Err(format!("in use by {}", users.join(", ")));
    }
    Ok(())
}

/// Shared cache eligibility for planning and explanations. Returns idle days.
pub(crate) fn agent_cache_eligibility(
    totals: &Totals,
    now: u64,
    min_days: u64,
    agent_name: &str,
    running: bool,
    outer: Option<&Path>,
) -> Result<u64, String> {
    if let Some(outer) = outer {
        return Err(format!("inside another agent folder: {}", display(outer)));
    }
    if running {
        return Err(format!("{agent_name} is running"));
    }
    let idle = totals.idle_days(now).unwrap_or(0);
    if idle < min_days {
        return Err(format!(
            "changed {} — needs {}+ days idle",
            util::age(Some(idle)),
            min_days
        ));
    }
    if totals.reclaimable_bytes == 0 {
        return Err("nothing to free".into());
    }
    Ok(idle)
}

pub fn make_plan(report: &Report, opts: &PlanOptions) -> Plan {
    let now = report.generated;
    let procs = sys::process_names();
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    let mut hints = Vec::new();
    let mut planned_wt: Vec<String> = Vec::new();
    let kept = config::load().keep_paths();
    let downloads = download_paths(&report.adapters);

    if opts.worktrees {
        for w in &report.worktrees {
            let label = format!(
                "{} worktree {}",
                w.agent,
                w.branch.as_deref().unwrap_or("(detached)")
            );
            match kept
                .check(&w.path)
                .and_then(|()| keep_downloads(&w.path, &downloads))
                .and_then(|()| check_worktree(w, now, opts.worktree_days))
            {
                Ok(reason) => {
                    planned_wt.push(paths::slashed(&w.path));
                    items.push(PlanItem {
                        kind: ItemKind::Worktree,
                        path: w.path.clone(),
                        repo: w.repo.clone(),
                        agent: w.agent.clone(),
                        label,
                        reason,
                        bytes: w.totals.reclaimable_bytes,
                        newest_mtime: w.totals.newest_mtime,
                    })
                }
                Err(reason) => {
                    if w.prunable {
                        if let Some(r) = &w.repo {
                            hints.push(format!("git -C \"{}\" worktree prune", display(r)));
                        }
                    }
                    skipped.push(Skipped {
                        path: w.path.clone(),
                        label,
                        reason,
                        bytes: w.totals.reclaimable_bytes,
                    })
                }
            }
        }
    }

    if opts.build {
        for e in &report.eco {
            let s = paths::slashed(&e.path);
            if planned_wt.iter().any(|w| s.starts_with(&format!("{w}/"))) {
                continue; // removed together with its worktree
            }
            let label = format!("{} ({})", e.rule.dir, e.rule.ecosystem);
            match kept
                .check(&e.path)
                .and_then(|()| keep_downloads(&e.path, &downloads))
                .and_then(|()| {
                    check_build(
                        &e.path,
                        e.totals.idle_days(now),
                        e.totals.reclaimable_bytes,
                        opts.build_days,
                        &procs,
                    )
                }) {
                Ok(reason) => items.push(PlanItem {
                    kind: ItemKind::Build,
                    path: e.path.clone(),
                    repo: None,
                    agent: if e.worktree.is_some() {
                        "worktree".into()
                    } else {
                        "project".into()
                    },
                    label,
                    reason,
                    bytes: e.totals.reclaimable_bytes,
                    newest_mtime: e.totals.newest_mtime,
                }),
                Err(reason) => skipped.push(Skipped {
                    path: e.path.clone(),
                    label,
                    reason,
                    bytes: e.totals.reclaimable_bytes,
                }),
            }
        }
    }

    if opts.agent_caches {
        for a in report
            .agents
            .iter()
            .filter(|a| !a.nested && a.class == Class::Regenerable)
        {
            let label = format!("{} {}", a.agent, a.what);
            let adapter = report.adapters.iter().find(|x| x.id == a.adapter);
            let running = adapter.is_some_and(|ad| agent_running(ad, &procs));
            let reason = kept
                .check(&a.path)
                .and_then(|()| keep_downloads(&a.path, &downloads))
                .and_then(|()| {
                    agent_cache_eligibility(
                        &a.totals,
                        now,
                        opts.worktree_days,
                        &a.agent,
                        running,
                        None,
                    )
                })
                .map(|idle| format!("regenerable {}, idle {}", a.what, util::age(Some(idle))));
            match reason {
                Ok(reason) => items.push(PlanItem {
                    kind: ItemKind::AgentCache,
                    path: a.path.clone(),
                    repo: None,
                    agent: a.adapter.clone(),
                    label,
                    reason,
                    bytes: a.totals.reclaimable_bytes,
                    newest_mtime: a.totals.newest_mtime,
                }),
                Err(reason) => skipped.push(Skipped {
                    path: a.path.clone(),
                    label,
                    reason,
                    bytes: a.totals.reclaimable_bytes,
                }),
            }
        }
    }

    // Vendor tools first, where they exist.
    let present: HashSet<&str> = report
        .agents
        .iter()
        .map(|a| a.adapter.as_str())
        .chain(report.worktrees.iter().map(|w| w.agent.as_str()))
        .collect();
    for a in &report.adapters {
        if let (true, Some(c)) = (present.contains(a.id.as_str()), &a.cleanup) {
            hints.push(format!("{}: {c}", a.name));
        }
    }
    hints.sort();
    hints.dedup();

    items.sort_by_key(|i| std::cmp::Reverse(i.bytes));
    skipped.sort_by_key(|s| std::cmp::Reverse(s.bytes));
    Plan {
        id: util::new_id(),
        created: now,
        items,
        skipped,
        hints,
        warnings: report.warnings.clone(),
    }
}

// ---------------------------------------------------------------------------
// Persistence

fn plans_dir() -> PathBuf {
    paths::data_dir().join("plans")
}

fn quarantine_dir() -> PathBuf {
    paths::data_dir().join("quarantine")
}

fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

pub fn plan_to_json(p: &Plan) -> Value {
    let items = p
        .items
        .iter()
        .enumerate()
        .map(|(idx, i)| {
            Value::obj(vec![
                ("number", (idx + 1).into()),
                ("kind", i.kind.as_str().into()),
                ("path", display(&i.path).into()),
                ("repo", i.repo.as_ref().map(|r| display(r)).into()),
                ("agent", i.agent.as_str().into()),
                ("label", i.label.as_str().into()),
                ("reason", i.reason.as_str().into()),
                ("bytes", i.bytes.into()),
                ("newest_mtime", i.newest_mtime.into()),
            ])
        })
        .collect::<Vec<_>>();
    let skipped = p
        .skipped
        .iter()
        .map(|s| {
            Value::obj(vec![
                ("path", display(&s.path).into()),
                ("label", s.label.as_str().into()),
                ("reason", s.reason.as_str().into()),
                ("bytes", s.bytes.into()),
            ])
        })
        .collect::<Vec<_>>();
    Value::obj(vec![
        ("schema_version", 1u64.into()),
        ("id", p.id.as_str().into()),
        ("created", p.created.into()),
        ("total_bytes", p.total().into()),
        ("items", items.into()),
        ("skipped", skipped.into()),
        (
            "hints",
            p.hints
                .iter()
                .map(|h| Value::from(h.as_str()))
                .collect::<Vec<_>>()
                .into(),
        ),
        (
            "warnings",
            p.warnings
                .iter()
                .map(|w| Value::from(w.as_str()))
                .collect::<Vec<_>>()
                .into(),
        ),
    ])
}

fn plan_from_json(v: &Value) -> Result<Plan, String> {
    let s = |o: &Value, k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
    let n = |o: &Value, k: &str| o.get(k).and_then(Value::as_u64).unwrap_or(0);
    let mut items = Vec::new();
    for i in v.get("items").and_then(Value::as_arr).unwrap_or(&[]) {
        items.push(PlanItem {
            kind: ItemKind::parse(&s(i, "kind").unwrap_or_default()).ok_or("bad item kind")?,
            path: PathBuf::from(s(i, "path").ok_or("item without path")?),
            repo: s(i, "repo").map(PathBuf::from),
            agent: s(i, "agent").unwrap_or_default(),
            label: s(i, "label").unwrap_or_default(),
            reason: s(i, "reason").unwrap_or_default(),
            bytes: n(i, "bytes"),
            newest_mtime: n(i, "newest_mtime"),
        });
    }
    Ok(Plan {
        id: s(v, "id").ok_or("plan without id")?,
        created: n(v, "created"),
        items,
        skipped: Vec::new(),
        hints: Vec::new(),
        warnings: v
            .get("warnings")
            .and_then(Value::as_arr)
            .unwrap_or(&[])
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
    })
}

pub fn save(p: &Plan) -> io::Result<PathBuf> {
    let path = plans_dir().join(format!("{}.json", p.id));
    write_atomic(&path, &plan_to_json(p).pretty())?;
    Ok(path)
}

/// Plan ids are what `util::new_id` makes: ASCII letters, digits and `-`.
/// Anything else (empty, `..`, `/`, `\`) could reach outside the plans or
/// quarantine folder, so it is refused.
pub fn check_plan_id(id: &str) -> Result<(), String> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err("bad plan id".into());
    }
    Ok(())
}

/// Load a plan by id, or the newest plan for `"latest"`.
pub fn load(id: &str) -> Result<Plan, String> {
    let dir = plans_dir();
    let id = if id == "latest" {
        fs::read_dir(&dir)
            .map_err(|_| "no plans yet; run `agentdisk plan` first".to_string())?
            .flatten()
            .filter_map(|entry| {
                if !entry.file_type().ok()?.is_file() {
                    return None;
                }
                let name = entry.file_name();
                let id = name.to_str()?.strip_suffix(".json")?;
                check_plan_id(id).ok()?;
                Some((entry.metadata().ok()?.modified().ok()?, id.to_owned()))
            })
            .max()
            .map(|(_, id)| id)
            .ok_or("no plans yet; run `agentdisk plan` first")?
    } else {
        id.to_string()
    };
    check_plan_id(&id)?;
    let text = fs::read_to_string(dir.join(format!("{id}.json")))
        .map_err(|_| format!("plan '{id}' not found"))?;
    plan_from_json(&json::parse(&text)?)
}

/// One saved plan file, as `agentdisk plans` lists it.
#[derive(Debug, Clone)]
pub struct PlanSummary {
    pub id: String,
    pub created: u64,
    pub items: usize,
    pub bytes: u64,
    /// "empty", "not applied", the journal states ("applied", "restored",
    /// "purged"; several are joined with ", "), or "unreadable".
    pub state: String,
    /// Why the file could not be read.
    pub error: Option<String>,
}

fn plan_state(plan: &Plan) -> String {
    let mut states: Vec<String> = Vec::new();
    for e in read_journal(&plan.id) {
        let s = if e.state == "quarantined" {
            "applied".to_string()
        } else {
            e.state
        };
        if !states.contains(&s) {
            states.push(s);
        }
    }
    if !states.is_empty() {
        states.join(", ")
    } else if plan.items.is_empty() {
        "empty".into()
    } else {
        "not applied".into()
    }
}

/// Every plan file in the plans folder, newest first. Reads only.
pub fn list_plans() -> Vec<PlanSummary> {
    let Ok(entries) = fs::read_dir(plans_dir()) else {
        return Vec::new();
    };
    let mut out: Vec<PlanSummary> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".json")?.to_string();
            let plan = fs::read_to_string(e.path())
                .map_err(|e| e.to_string())
                .and_then(|t| json::parse(&t))
                .and_then(|v| plan_from_json(&v));
            Some(match plan {
                Ok(p) => PlanSummary {
                    id,
                    created: p.created,
                    items: p.items.len(),
                    bytes: p.total(),
                    state: plan_state(&p),
                    error: None,
                },
                Err(e) => PlanSummary {
                    id,
                    created: 0,
                    items: 0,
                    bytes: 0,
                    state: "unreadable".into(),
                    error: Some(e),
                },
            })
        })
        .collect();
    out.sort_by(|a, b| (b.created, &b.id).cmp(&(a.created, &a.id)));
    out
}

/// What `plans --prune` removed (or would remove) and what it left alone for a
/// reason the user should hear about.
#[derive(Debug, Default)]
pub struct PruneReport {
    pub removed: Vec<PlanSummary>,
    /// Plan files left alone that need a word: (id, why).
    pub kept: Vec<(String, String)>,
    /// Plans left alone because they are in use (applied) or too new.
    pub kept_count: usize,
    /// Plan files that could not be removed: (id, why).
    pub failed: Vec<(String, String)>,
}

/// True when what is in quarantine for the plan is unknown, so its plan file must
/// stay: the journal file cannot be read in full (not JSON, not a list, or with an
/// entry `read_journal` drops), or an item was moved that the journal does not
/// record (there is no journal, or `apply` stopped before it wrote the new entry
/// into one that `restore` or `purge` had left behind).
fn journal_unreadable(plan_id: &str) -> bool {
    match fs::read_to_string(journal_path(plan_id)) {
        Ok(text) => {
            let journal = read_journal(plan_id);
            json::parse(&text)
                .ok()
                .and_then(|v| v.as_arr().map(<[Value]>::len))
                .is_none_or(|n| n != journal.len())
                || moved_without_journal(
                    plan_id,
                    &journal
                        .iter()
                        .map(|e| e.quarantine.clone())
                        .collect::<Vec<_>>(),
                )
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => moved_without_journal(plan_id, &[]),
        Err(_) => true,
    }
}

/// True when `apply` may have moved an item for this plan but never wrote the
/// journal (it stopped between the move and the write): the plan's quarantine
/// folder holds an entry, or an item's parent holds the same-volume fallback
/// `.agentdisk-quarantine/<plan>-<NNN>-<name>`. The plan file is then the only
/// record of where the item came from. `known` are the quarantine paths the
/// journal already records; only an entry outside them counts.
fn moved_without_journal(plan_id: &str, known: &[PathBuf]) -> bool {
    let in_quarantine = fs::read_dir(quarantine_dir().join(plan_id))
        .map(|d| {
            d.flatten().any(|e| {
                e.file_name().to_str().is_some_and(is_entry_name) && !known.contains(&e.path())
            })
        })
        .unwrap_or(false);
    if in_quarantine {
        return true;
    }
    let plan = fs::read_to_string(plans_dir().join(format!("{plan_id}.json")))
        .map_err(|e| e.to_string())
        .and_then(|t| json::parse(&t))
        .and_then(|v| plan_from_json(&v));
    let Ok(plan) = plan else { return true };
    let prefix = format!("{plan_id}-");
    plan.items.iter().any(|item| {
        item.path.parent().is_some_and(|parent| {
            fs::read_dir(parent.join(".agentdisk-quarantine")).is_ok_and(|d| {
                d.flatten().any(|e| {
                    e.file_name().to_string_lossy().starts_with(&prefix)
                        && !known.contains(&e.path())
                })
            })
        })
    })
}

/// Remove the saved plan files nobody needs any more: state `empty`, `restored`
/// or `purged`, and `not applied` plans older than `older_than_days`. Never an
/// `applied` plan (`restore` and `purge --plan` need its id), never an
/// unreadable file, and never anything outside the plans folder: each path is
/// built from a checked id. With `dry_run` nothing is removed.
pub fn prune_plans(older_than_days: u64, dry_run: bool) -> PruneReport {
    let now = size::now_secs();
    let min_age_secs = older_than_days.saturating_mul(86_400);
    let mut report = PruneReport::default();
    for plan in list_plans() {
        if let Some(why) = &plan.error {
            report
                .kept
                .push((plan.id.clone(), format!("unreadable, left alone: {why}")));
            continue;
        }
        if check_plan_id(&plan.id).is_err() {
            report
                .kept
                .push((plan.id.clone(), "not a valid plan id, left alone".into()));
            continue;
        }
        let unused = plan
            .state
            .split(", ")
            .all(|s| matches!(s, "restored" | "purged"));
        let stale = plan.state == "not applied"
            && plan.created > 0
            && now.saturating_sub(plan.created) >= min_age_secs;
        if !(plan.state == "empty" || unused || stale) {
            report.kept_count += 1;
            continue;
        }
        if journal_unreadable(&plan.id) {
            report.kept.push((
                plan.id.clone(),
                "its quarantine journal cannot be read, left alone".into(),
            ));
            continue;
        }
        if !dry_run {
            let path = plans_dir().join(format!("{}.json", plan.id));
            if let Err(e) = fs::remove_file(&path) {
                report.failed.push((plan.id.clone(), e.to_string()));
                continue;
            }
        }
        report.removed.push(plan);
    }
    report
}

pub fn plans_to_json(plans: &[PlanSummary]) -> Value {
    let list = plans
        .iter()
        .map(|p| {
            Value::obj(vec![
                ("id", p.id.as_str().into()),
                ("created", p.created.into()),
                ("items", p.items.into()),
                ("total_bytes", p.bytes.into()),
                ("state", p.state.as_str().into()),
                ("error", p.error.clone().into()),
            ])
        })
        .collect::<Vec<_>>();
    Value::obj(vec![
        ("schema_version", 1u64.into()),
        ("plans", list.into()),
    ])
}

pub fn render_plans(plans: &[PlanSummary]) -> String {
    if plans.is_empty() {
        return "No saved plans. Make one with: agentdisk plan\n".into();
    }
    let now = size::now_secs();
    let rows: Vec<Vec<String>> = plans
        .iter()
        .map(|p| {
            if let Some(e) = &p.error {
                let q = || "?".to_string();
                return vec![p.id.clone(), q(), q(), q(), format!("unreadable: {e}")];
            }
            let created = (p.created > 0).then(|| now.saturating_sub(p.created) / 86_400);
            let state = if p.state.split(", ").any(|s| s == "applied") {
                format!("{} (restore with: agentdisk restore {})", p.state, p.id)
            } else {
                p.state.clone()
            };
            vec![
                p.id.clone(),
                util::age(created),
                p.items.to_string(),
                human(p.bytes),
                state,
            ]
        })
        .collect();
    table(
        &["Plan", "Created", "Items", "Frees", "State"],
        &rows,
        &[2, 3],
    )
}

pub fn render_plan(p: &Plan, path: Option<&Path>) -> String {
    render_plan_with_paths(p, path, false)
}

pub fn render_plan_with_paths(p: &Plan, path: Option<&Path>, full_paths: bool) -> String {
    let mut out = format!("agentdisk plan {}\n", p.id);
    out.push_str("This is only a plan. Nothing was moved or deleted.\n\n");
    if p.items.is_empty() {
        out.push_str(if p.warnings.is_empty() {
            "Nothing is safe to clean right now.\n"
        } else {
            "Nothing to clean, but the scan had warnings.\n"
        });
    } else {
        out.push_str(&format!(
            "WOULD MOVE TO QUARANTINE ({} items, {})\n",
            p.items.len(),
            human(p.total())
        ));
        let rows: Vec<Vec<String>> = p
            .items
            .iter()
            .enumerate()
            .map(|(idx, i)| {
                vec![
                    (idx + 1).to_string(),
                    human(i.bytes),
                    i.label.clone(),
                    i.reason.clone(),
                    util::table_path(&i.path, 60, full_paths),
                ]
            })
            .collect();
        out.push_str(&table(
            &["#", "Frees", "What", "Why it is safe", "Path"],
            &rows,
            &[0, 1],
        ));
    }
    if !p.skipped.is_empty() {
        out.push_str(&format!("\nSKIPPED ({})\n", p.skipped.len()));
        let rows: Vec<Vec<String>> = p
            .skipped
            .iter()
            .take(30)
            .map(|s| {
                vec![
                    human(s.bytes),
                    s.label.clone(),
                    s.reason.clone(),
                    util::table_path(&s.path, 60, full_paths),
                ]
            })
            .collect();
        out.push_str(&table(
            &["Size", "What", "Why skipped", "Path"],
            &rows,
            &[0],
        ));
        if p.skipped.len() > 30 {
            out.push_str(&format!("  … and {} more\n", p.skipped.len() - 30));
        }
    }
    if !p.warnings.is_empty() {
        out.push_str("\nWARNINGS\n");
        for warning in &p.warnings {
            out.push_str(&format!("  - {warning}\n"));
        }
    }
    if !p.hints.is_empty() {
        out.push_str("\nVENDOR CLEANUP COMMANDS (try these first)\n");
        for h in &p.hints {
            out.push_str(&format!("  {h}\n"));
        }
    }
    if let Some(path) = path {
        out.push_str(&format!("\nPlan saved: {}\n", display(path)));
    }
    if !p.items.is_empty() {
        out.push_str(&format!(
            "\nTo apply, a human runs in a terminal:\n  agentdisk apply {}\nand types the code {} to confirm.\nItems go to quarantine first; `agentdisk restore {}` brings them back.\n",
            p.id,
            p.code(),
            p.id
        ));
        out.push_str(&format!(
            "To move selected items, use `agentdisk apply {} --only 1` with the numbers you want.\n",
            p.id
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Apply / restore / purge

#[derive(Debug, Clone)]
pub struct JournalEntry {
    pub original: PathBuf,
    pub quarantine: PathBuf,
    pub kind: ItemKind,
    pub repo: Option<PathBuf>,
    pub bytes: u64,
    pub moved_at: u64,
    /// "quarantined" | "restored" | "purged"
    pub state: String,
}

fn journal_path(plan_id: &str) -> PathBuf {
    quarantine_dir().join(plan_id).join("journal.json")
}

fn write_journal(plan_id: &str, entries: &[JournalEntry]) -> io::Result<()> {
    check_plan_id(plan_id).map_err(io::Error::other)?;
    let v: Vec<Value> = entries
        .iter()
        .map(|e| {
            Value::obj(vec![
                ("original", display(&e.original).into()),
                ("quarantine", display(&e.quarantine).into()),
                ("kind", e.kind.as_str().into()),
                ("repo", e.repo.as_ref().map(|r| display(r)).into()),
                ("bytes", e.bytes.into()),
                ("moved_at", e.moved_at.into()),
                ("state", e.state.as_str().into()),
            ])
        })
        .collect();
    write_atomic(&journal_path(plan_id), &Value::Arr(v).pretty())
}

pub fn read_journal(plan_id: &str) -> Vec<JournalEntry> {
    if check_plan_id(plan_id).is_err() {
        return Vec::new();
    }
    let Ok(text) = fs::read_to_string(journal_path(plan_id)) else {
        return Vec::new();
    };
    let Ok(v) = json::parse(&text) else {
        return Vec::new();
    };
    v.as_arr()
        .unwrap_or(&[])
        .iter()
        .filter_map(|e| {
            let s = |k: &str| e.get(k).and_then(Value::as_str).map(str::to_string);
            Some(JournalEntry {
                original: PathBuf::from(s("original")?),
                quarantine: PathBuf::from(s("quarantine")?),
                kind: ItemKind::parse(&s("kind")?)?,
                repo: s("repo").map(PathBuf::from),
                bytes: e.get("bytes").and_then(Value::as_u64).unwrap_or(0),
                moved_at: e.get("moved_at").and_then(Value::as_u64).unwrap_or(0),
                state: s("state").unwrap_or_else(|| "quarantined".into()),
            })
        })
        .collect()
}

/// Plan ids that have a quarantine journal.
pub fn quarantined_plans() -> Vec<String> {
    let mut ids: Vec<String> = fs::read_dir(quarantine_dir())
        .map(|r| {
            r.flatten()
                .filter(|e| e.path().join("journal.json").exists())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|id| check_plan_id(id).is_ok())
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

/// Re-check an item right before moving it.
fn recheck(
    item: &PlanItem,
    procs: &[String],
    adapters: &[Adapter],
    threads: usize,
) -> Result<(), String> {
    if !item.path.exists() {
        return Err("no longer exists".into());
    }
    keep_downloads(&item.path, &download_paths(adapters))?;
    let t = size::measure(&item.path, threads).map_err(|e| e.to_string())?;
    if t.newest_mtime > item.newest_mtime {
        return Err("changed since the plan was made".into());
    }
    let now = size::now_secs();
    match item.kind {
        ItemKind::Worktree => {
            let repo = item.repo.as_ref().ok_or("worktree without repo")?;
            let key = paths::slashed(&paths::canon(&item.path));
            let w = git::worktrees(repo)
                .into_iter()
                .find(|w| paths::slashed(&paths::canon(&w.path)) == key)
                .ok_or("git no longer lists this worktree")?;
            if w.is_main {
                return Err("this is the main worktree".into());
            }
            let wi = WorktreeItem {
                dirty: git::dirty_files(&w.path).map(|d| d.len()),
                path: w.path,
                repo: Some(repo.clone()),
                agent: item.agent.clone(),
                head: w.head,
                branch: w.branch,
                locked: w.locked,
                prunable: w.prunable,
                orphan: false,
                lockfile: None,
                totals: t,
            };
            check_worktree(&wi, now, 0).map(|_| ())
        }
        ItemKind::Build => check_build(
            &item.path,
            Some(u64::MAX),
            t.reclaimable_bytes.max(1),
            0,
            procs,
        )
        .map(|_| ()),
        ItemKind::AgentCache => check_agent_cache(item, adapters, procs, sys::processes_using),
    }
}

#[derive(Debug, Default)]
pub struct ApplyOutcome {
    pub moved: Vec<JournalEntry>,
    pub skipped: Vec<(PathBuf, String)>,
}

/// Move every still-safe item into quarantine. With `dry_run`, only re-check.
pub fn apply(plan: &Plan, dry_run: bool) -> ApplyOutcome {
    apply_items(plan, None, dry_run)
}

/// Re-check and apply only the specified one-based plan numbers. None selects all items.
pub fn apply_selected(
    plan: &Plan,
    numbers: Option<&HashSet<usize>>,
    dry_run: bool,
) -> Result<ApplyOutcome, String> {
    plan.validate_selection(numbers)?;
    Ok(apply_items(plan, numbers, dry_run))
}

fn apply_items(plan: &Plan, numbers: Option<&HashSet<usize>>, dry_run: bool) -> ApplyOutcome {
    let procs = sys::process_names();
    let cfg = config::load();
    let kept = cfg.keep_paths();
    let (adapters, _) = scan::load_adapters(&cfg.adapters);
    let threads = size::default_threads();
    let mut out = ApplyOutcome::default();
    let mut journal = read_journal(&plan.id);
    let qroot = quarantine_dir().join(&plan.id);

    for (idx, item) in plan.selected_items(numbers) {
        if journal
            .iter()
            .any(|j| j.original == item.path && j.state == "quarantined")
        {
            out.skipped
                .push((item.path.clone(), "already in quarantine".into()));
            continue;
        }
        if let Err(e) = kept
            .check(&item.path)
            .and_then(|()| recheck(item, &procs, &adapters, threads))
        {
            out.skipped.push((item.path.clone(), e));
            continue;
        }
        let name = item
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "item".into());
        let entry_name = format!("{idx:03}-{name}");
        if dry_run {
            out.moved.push(JournalEntry {
                original: item.path.clone(),
                quarantine: qroot.join(&entry_name),
                kind: item.kind,
                repo: item.repo.clone(),
                bytes: item.bytes,
                moved_at: size::now_secs(),
                state: "dry-run".into(),
            });
            continue;
        }
        let primary = qroot.join(&entry_name);
        let moved_to = fs::create_dir_all(&qroot)
            .and_then(|_| fs::rename(&item.path, &primary))
            .map(|_| primary)
            .or_else(|_| {
                // Different volume: quarantine next to the item instead.
                let parent = item
                    .path
                    .parent()
                    .ok_or_else(|| io::Error::other("no parent"))?;
                let side = parent
                    .join(".agentdisk-quarantine")
                    .join(format!("{}-{entry_name}", plan.id));
                fs::create_dir_all(side.parent().unwrap())?;
                fs::rename(&item.path, &side).map(|_| side)
            });
        match moved_to {
            Ok(q) => {
                let e = JournalEntry {
                    original: item.path.clone(),
                    quarantine: q,
                    kind: item.kind,
                    repo: item.repo.clone(),
                    bytes: item.bytes,
                    moved_at: size::now_secs(),
                    state: "quarantined".into(),
                };
                journal.push(e.clone());
                // Write after every move so a crash never loses track.
                if let Err(err) = write_journal(&plan.id, &journal) {
                    out.skipped.push((
                        item.path.clone(),
                        format!("moved, but journal write failed: {err}"),
                    ));
                }
                out.moved.push(e);
            }
            Err(e) => out.skipped.push((
                item.path.clone(),
                format!("could not move (in use or no permission): {e}"),
            )),
        }
    }
    out
}

/// `apply` names entries `<NNN>-<name>` (`{idx:03}-{name}`).
fn is_entry_name(name: &str) -> bool {
    let digits = name.bytes().take_while(u8::is_ascii_digit).count();
    digits >= 3 && name.as_bytes().get(digits) == Some(&b'-')
}

/// A journal entry may only be restored or purged when its quarantine path
/// is an entry `apply` made for this plan: `<quarantine>/<plan>/<NNN>-<name>`,
/// or `<parent of original>/.agentdisk-quarantine/<plan>-<NNN>-<name>` when
/// the item was on another volume. Folders are compared after resolving
/// links, so a `..` or a link that leads elsewhere counts as outside, and the
/// entry itself must not be a link.
fn check_in_quarantine(plan_id: &str, e: &JournalEntry) -> Result<(), String> {
    check_plan_id(plan_id)?;
    let q = &e.quarantine;
    let outside = || {
        format!(
            "{}: not inside the quarantine folder of plan {plan_id}; left as it is",
            display(q)
        )
    };
    if !q.is_absolute()
        || q.components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(outside());
    }
    let (Some(parent), Some(name)) = (q.parent(), q.file_name().and_then(|n| n.to_str())) else {
        return Err(outside());
    };
    let meta = fs::symlink_metadata(q).map_err(|err| format!("{}: {err}", display(q)))?;
    if meta.file_type().is_symlink() {
        return Err(outside());
    }
    let Ok(parent) = fs::canonicalize(parent) else {
        return Err(outside());
    };
    let in_plan_folder = is_entry_name(name)
        && fs::canonicalize(quarantine_dir().join(plan_id))
            .is_ok_and(|root| scan::key(&root) == scan::key(&parent));
    let next_to_original = parent
        .file_name()
        .is_some_and(|n| n == ".agentdisk-quarantine")
        && name
            .strip_prefix(&format!("{plan_id}-"))
            .is_some_and(is_entry_name)
        && match (parent.parent(), e.original.parent().map(fs::canonicalize)) {
            (Some(pp), Some(Ok(op))) => scan::key(pp) == scan::key(&op),
            _ => false,
        };
    if in_plan_folder || next_to_original {
        Ok(())
    } else {
        Err(outside())
    }
}

/// Result of checking or moving one active entry in journal order.
pub struct RestoreItem {
    pub entry: JournalEntry,
    pub reason: Option<String>,
}

#[derive(Default)]
pub struct RestoreReport {
    pub dry_run: bool,
    pub items: Vec<RestoreItem>,
    /// A plan or journal error that does not belong to any one item.
    pub error: Option<String>,
}

impl RestoreReport {
    pub fn problems(&self) -> impl Iterator<Item = &str> {
        self.items
            .iter()
            .filter_map(|item| item.reason.as_deref())
            .chain(self.error.as_deref())
    }

    pub fn ready_count(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.reason.is_none())
            .count()
    }

    pub fn to_json(&self) -> Value {
        let dry_run = self.dry_run;
        let ready = self.ready_count();
        let items = self
            .items
            .iter()
            .map(|item| {
                let mut fields = vec![
                    ("original", display(&item.entry.original).into()),
                    ("quarantine", display(&item.entry.quarantine).into()),
                ];
                match &item.reason {
                    Some(reason) => {
                        fields.push(("action", "skipped".into()));
                        fields.push(("reason", reason.as_str().into()));
                    }
                    None => fields.push((
                        "action",
                        if dry_run { "would_restore" } else { "restored" }.into(),
                    )),
                }
                Value::obj(fields)
            })
            .collect();
        Value::obj(vec![
            ("schema_version", 1u64.into()),
            ("dry_run", dry_run.into()),
            ("items", Value::Arr(items)),
            ("restored", (if dry_run { 0 } else { ready }).into()),
            ("would_restore", (if dry_run { ready } else { 0 }).into()),
            ("skipped", (self.items.len() - ready).into()),
            ("error", self.error.as_deref().into()),
        ])
    }
}

fn check_restore(plan_id: &str, entry: &JournalEntry) -> Result<(), String> {
    check_in_quarantine(plan_id, entry)?;
    if entry.original.exists() {
        return Err(format!(
            "{} exists again; left the copy in {}",
            display(&entry.original),
            display(&entry.quarantine)
        ));
    }
    Ok(())
}

/// Preview or restore active entries. A preview reports the checks on the
/// current paths without attempting the move or writing the journal.
pub fn restore_report(plan_id: &str, dry_run: bool) -> RestoreReport {
    let mut report = RestoreReport {
        dry_run,
        ..Default::default()
    };
    if let Err(err) = check_plan_id(plan_id) {
        report.error = Some(err);
        return report;
    }
    let mut journal = read_journal(plan_id);
    if journal.is_empty() {
        report.error = Some(format!("nothing in quarantine for plan '{plan_id}'"));
        return report;
    }
    for entry in journal
        .iter_mut()
        .filter(|entry| entry.state == "quarantined")
    {
        let result = check_restore(plan_id, entry).and_then(|()| {
            if !dry_run {
                if let Some(parent) = entry.original.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                fs::rename(&entry.quarantine, &entry.original)
                    .map_err(|err| format!("{}: {err}", display(&entry.original)))?;
                entry.state = "restored".into();
            }
            Ok(())
        });
        report.items.push(RestoreItem {
            entry: entry.clone(),
            reason: result.err(),
        });
    }
    if !dry_run {
        if let Err(err) = write_journal(plan_id, &journal) {
            report.error = Some(format!("journal write failed: {err}"));
        }
    }
    report
}

/// Move quarantined items of a plan back. Returns (restored, problems).
pub fn restore(plan_id: &str) -> (Vec<JournalEntry>, Vec<String>) {
    let report = restore_report(plan_id, false);
    let problems = report.problems().map(str::to_owned).collect();
    let restored = report
        .items
        .into_iter()
        .filter(|i| i.reason.is_none())
        .map(|i| i.entry)
        .collect();
    (restored, problems)
}

/// (entries `purge` may delete with their plan id, entries left out and why,
/// total number of quarantined entries before filtering by age).
pub type PurgeList = (Vec<(String, JournalEntry)>, Vec<String>, usize);

/// Quarantined entries older than `min_days` (all plans, or one). Entries
/// whose quarantine path is not inside their plan's quarantine are left out
/// and reported. A bad plan id is an error.
pub fn purge_candidates(plan: Option<&str>, min_days: u64) -> Result<PurgeList, String> {
    let now = size::now_secs();
    let min_age_secs = min_days.saturating_mul(86_400);
    let ids = match plan {
        Some(p) => {
            check_plan_id(p)?;
            vec![p.to_string()]
        }
        None => quarantined_plans(),
    };
    let mut out = Vec::new();
    let mut refused = Vec::new();
    let mut quarantined = 0;
    for id in ids {
        for e in read_journal(&id)
            .into_iter()
            .filter(|e| e.state == "quarantined")
        {
            quarantined += 1;
            if now.saturating_sub(e.moved_at) >= min_age_secs {
                match check_in_quarantine(&id, &e) {
                    Ok(()) => out.push((id.clone(), e)),
                    Err(why) => refused.push(why),
                }
            }
        }
    }
    Ok((out, refused, quarantined))
}

/// Permanently delete quarantined entries. Returns (freed bytes, problems).
pub fn purge(entries: &[(String, JournalEntry)]) -> (u64, Vec<String>) {
    let mut freed = 0;
    let mut problems = Vec::new();
    let mut by_plan: std::collections::BTreeMap<String, Vec<PathBuf>> = Default::default();
    for (id, e) in entries {
        // Checked again here: the journal may have changed since the list
        // was shown, and only quarantine entries may ever be deleted.
        if let Err(why) = check_in_quarantine(id, e) {
            problems.push(why);
            continue;
        }
        // For worktrees, find git's admin folder (<repo>/.git/worktrees/<name>)
        // before deleting, so only *this* record is removed. Running a global
        // `git worktree prune` could drop records of other quarantined
        // worktrees and break their restore.
        let admin = (e.kind == ItemKind::Worktree)
            .then(|| worktree_admin_dir(&e.quarantine))
            .flatten();
        sys::make_writable(&e.quarantine);
        match fs::remove_dir_all(&e.quarantine) {
            Ok(()) => {
                freed += e.bytes;
                by_plan
                    .entry(id.clone())
                    .or_default()
                    .push(e.quarantine.clone());
                if let Some(admin) = admin {
                    let _ = fs::remove_dir_all(admin); // branch and commits stay
                }
                if let Some(side) = e
                    .quarantine
                    .parent()
                    .filter(|p| p.ends_with(".agentdisk-quarantine"))
                {
                    let _ = fs::remove_dir(side); // only if empty
                }
            }
            Err(err) => problems.push(format!("{}: {err}", display(&e.quarantine))),
        }
    }
    for (id, done) in by_plan {
        let mut journal = read_journal(&id);
        for j in journal.iter_mut() {
            if done.contains(&j.quarantine) {
                j.state = "purged".into();
            }
        }
        if let Err(e) = write_journal(&id, &journal) {
            problems.push(format!("journal write failed: {e}"));
        }
    }
    (freed, problems)
}

/// `<repo>/.git/worktrees/<name>` for a (moved) linked worktree folder.
fn worktree_admin_dir(wt: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(wt.join(".git")).ok()?;
    let gitdir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    let gitdir = if gitdir.is_absolute() {
        gitdir
    } else {
        wt.join(gitdir)
    };
    // Only ever remove a folder that really is a worktree admin dir.
    let parent_is_worktrees = gitdir
        .parent()
        .and_then(|p| p.file_name())
        .is_some_and(|n| n == "worktrees");
    (parent_is_worktrees && gitdir.join("HEAD").is_file() && gitdir.join("commondir").is_file())
        .then_some(gitdir)
}

/// Overview of everything in quarantine.
pub fn render_quarantine() -> String {
    let ids = quarantined_plans();
    let now = size::now_secs();
    let mut rows = Vec::new();
    for id in &ids {
        for e in read_journal(id) {
            rows.push(vec![
                id.clone(),
                e.state.clone(),
                human(e.bytes),
                util::age(Some(now.saturating_sub(e.moved_at) / 86_400)),
                util::short_path(&display(&e.original), 60),
            ]);
        }
    }
    if rows.is_empty() {
        return "Quarantine is empty.\n".into();
    }
    let mut out = String::from("QUARANTINE\n");
    out.push_str(&table(
        &["Plan", "State", "Size", "Moved", "Original path"],
        &rows,
        &[2, 3],
    ));
    out.push_str("\nRestore: agentdisk restore <plan>   Delete for good: agentdisk purge\n");
    out
}

/// Convenience used by the CLI and MCP server.
pub fn plan_now(opts: &PlanOptions) -> (Plan, Report) {
    let report = scan::run(&opts.scan);
    (make_plan(&report, opts), report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(unix, windows))]
    #[test]
    fn maven_target_requires_git_to_confirm_it_is_ignored() {
        let project = crate::testutil::temp_dir("maven-outside-git");
        let target = project.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(project.join("pom.xml"), "<project/>").unwrap();
        assert_eq!(
            check_build(&target, Some(30), 1024, 14, &[]),
            Err("not in a git worktree".into())
        );
        fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn ignored_entry_rules() {
        assert!(ignored_is_regenerable("node_modules/"));
        assert!(ignored_is_regenerable("packages/web/node_modules/"));
        assert!(ignored_is_regenerable("target/"));
        assert!(ignored_is_regenerable("debug.log"));
        assert!(!ignored_is_regenerable(".env"));
        assert!(!ignored_is_regenerable("secrets/key.pem"));
        assert!(!ignored_is_regenerable(".claude/settings.local.json"));
    }

    #[test]
    fn worktree_checks() {
        let base = WorktreeItem {
            path: PathBuf::from("/nonexistent/wt"),
            repo: Some(PathBuf::from("/nonexistent")),
            agent: "git".into(),
            head: Some("abc".into()),
            branch: Some("feat".into()),
            locked: false,
            prunable: false,
            orphan: false,
            dirty: Some(0),
            lockfile: None,
            totals: Default::default(),
        };
        let now = 100 * 86_400;
        let mut w = base.clone();
        w.locked = true;
        assert!(check_worktree(&w, now, 7).unwrap_err().contains("locked"));
        let mut w = base.clone();
        w.dirty = Some(3);
        assert!(check_worktree(&w, now, 7)
            .unwrap_err()
            .contains("uncommitted"));
        let mut w = base.clone();
        w.totals.newest_mtime = now - 86_400;
        assert!(check_worktree(&w, now, 7).unwrap_err().contains("idle"));
        let mut w = base;
        w.orphan = true;
        assert!(check_worktree(&w, now, 7).is_err());
    }

    /// An adapter whose folders live under `root`: a regenerable `cache`, a
    /// regenerable `history/tmp` inside the user-data `history`.
    fn fake_adapter(root: &Path) -> Adapter {
        let r = paths::slashed(root);
        crate::adapters::parse_adapter(&format!(
            r#"
id = "fake"
name = "Fake Agent"
processes = ["fakeagent"]

[[path]]
id = "cache"
path = "{r}/cache"
class = "regenerable"

[[path]]
id = "history"
path = "{r}/history"
class = "user-data"

[[path]]
id = "history-tmp"
path = "{r}/history/tmp"
class = "regenerable"
"#
        ))
        .unwrap()
    }

    fn cache_item(path: &Path) -> PlanItem {
        PlanItem {
            kind: ItemKind::AgentCache,
            path: path.to_path_buf(),
            repo: None,
            agent: "fake".into(),
            label: "Fake Agent cache".into(),
            reason: String::new(),
            bytes: 1,
            newest_mtime: u64::MAX,
        }
    }

    fn nobody(_: &Path) -> Vec<String> {
        Vec::new()
    }

    #[test]
    fn apply_checks_agent_caches_again() {
        let root = paths::canon(&crate::testutil::temp_dir("recheck-cache"));
        let cache = root.join("cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("log"), b"x").unwrap();
        fs::create_dir_all(root.join("history/tmp")).unwrap();
        let adapters = vec![fake_adapter(&root)];
        let item = cache_item(&cache);

        // All clear: the same item passes.
        assert_eq!(check_agent_cache(&item, &adapters, &[], nobody), Ok(()));
        assert_eq!(recheck(&item, &[], &adapters, 1), Ok(()));

        // The agent was started after the plan was made.
        let err = recheck(&item, &["fakeagent".into()], &adapters, 1).unwrap_err();
        assert!(err.contains("Fake Agent is running"), "{err}");

        // A process works in the folder.
        let err =
            check_agent_cache(&item, &adapters, &[], |_| vec!["vim (pid 42)".into()]).unwrap_err();
        assert!(err.contains("in use by vim (pid 42)"), "{err}");

        // An agent agentdisk does not know (or a hand-made plan).
        let mut unknown = item.clone();
        unknown.agent = "nobody".into();
        let err = recheck(&unknown, &[], &adapters, 1).unwrap_err();
        assert!(err.contains("not known"), "{err}");

        // A folder the adapter does not list as regenerable.
        let err = recheck(&cache_item(&root.join("history")), &[], &adapters, 1).unwrap_err();
        assert!(err.contains("no longer lists"), "{err}");

        // A regenerable folder inside another agent folder.
        let err = recheck(&cache_item(&root.join("history/tmp")), &[], &adapters, 1).unwrap_err();
        assert!(err.contains("inside another agent folder"), "{err}");

        // Replaced by a link.
        #[cfg(unix)]
        {
            let elsewhere = root.join("elsewhere");
            fs::create_dir_all(&elsewhere).unwrap();
            fs::rename(&cache, root.join("cache-old")).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &cache).unwrap();
            let err = recheck(&item, &[], &adapters, 1).unwrap_err();
            assert!(err.contains("no longer a plain folder"), "{err}");
            fs::remove_file(&cache).unwrap();
            fs::rename(root.join("cache-old"), &cache).unwrap();
        }

        // Gone.
        fs::remove_dir_all(&cache).unwrap();
        let err = recheck(&item, &[], &adapters, 1).unwrap_err();
        assert!(err.contains("no longer exists"), "{err}");
        fs::remove_dir_all(&root).unwrap();
    }

    /// The real `processes_using` (Linux only) sees a process whose working
    /// directory is the cache.
    #[cfg(target_os = "linux")]
    #[test]
    fn apply_skips_agent_cache_a_process_uses() {
        struct Kill(std::process::Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let root = paths::canon(&crate::testutil::temp_dir("recheck-busy"));
        let cache = root.join("cache");
        fs::create_dir_all(&cache).unwrap();
        let adapters = vec![fake_adapter(&root)];
        let item = cache_item(&cache);
        assert_eq!(recheck(&item, &[], &adapters, 1), Ok(()));
        let Ok(child) = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(&cache)
            .spawn()
        else {
            eprintln!("no `sleep` here; skipping");
            return;
        };
        let child = Kill(child);
        let err = recheck(&item, &[], &adapters, 1).unwrap_err();
        assert!(err.contains("in use by sleep"), "{err}");
        drop(child);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn selection_compares_canonical_path_components() {
        let root = paths::canon(&crate::testutil::temp_dir("selection-paths"));
        let parent = root.join("Parent");
        let child = parent.join("child");
        let sibling = root.join("Parent-old");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        let mut plan = make_plan(&Report::default(), &PlanOptions::default());
        plan.items = vec![
            cache_item(&parent),
            cache_item(&child),
            cache_item(&sibling),
        ];
        assert!(plan
            .validate_selection(Some(&HashSet::from([1, 2])))
            .is_ok());
        assert!(plan.validate_selection(Some(&HashSet::from([2]))).is_ok());
        let only_parent = HashSet::from([1]);
        assert!(apply_selected(&plan, Some(&only_parent), true).is_err());
        #[cfg(any(windows, target_os = "macos"))]
        {
            plan.items[0].path = root.join("PARENT");
            assert!(plan.validate_selection(Some(&only_parent)).is_err());
            plan.items[0].path = parent.clone();
        }
        #[cfg(unix)]
        {
            let link = root.join("alias");
            std::os::unix::fs::symlink(&parent, &link).unwrap();
            plan.items[1].path = link.join("child");
            assert!(plan.validate_selection(Some(&only_parent)).is_err());

            let selected = root.join("demo/node_modules");
            let separate = root.join(r"demo\node_modules").join("other/node_modules");
            fs::create_dir_all(&selected).unwrap();
            fs::create_dir_all(&separate).unwrap();
            plan.items = vec![cache_item(&selected), cache_item(&separate)];
            assert!(plan.validate_selection(Some(&only_parent)).is_ok());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn partial_dry_runs_keep_the_original_quarantine_names() {
        let root = crate::testutil::temp_dir("select-items");
        let mut plan = make_plan(&Report::default(), &PlanOptions::default());
        for name in ["one", "two"] {
            let path = root.join(name).join("node_modules");
            fs::create_dir_all(&path).unwrap();
            fs::write(path.parent().unwrap().join("package.json"), "{}").unwrap();
            let mut item = cache_item(&path);
            item.kind = ItemKind::Build;
            plan.items.push(item);
        }
        let json = plan_to_json(&plan);
        for (idx, item) in json
            .get("items")
            .unwrap()
            .as_arr()
            .unwrap()
            .iter()
            .enumerate()
        {
            assert_eq!(
                item.get("number").and_then(Value::as_u64),
                Some((idx + 1) as u64)
            );
        }
        for (number, name) in [(2, "001-node_modules"), (1, "000-node_modules")] {
            let outcome = apply_selected(&plan, Some(&HashSet::from([number])), true).unwrap();
            assert_eq!(outcome.moved.len(), 1, "{:?}", outcome.skipped);
            assert_eq!(outcome.moved[0].quarantine.file_name().unwrap(), name);
            assert!(outcome.moved[0].original.exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn plan_ids_are_checked() {
        for good in ["20261018-a1b2c3", "latest"] {
            assert_eq!(check_plan_id(good), Ok(()));
        }
        for bad in [
            "", "..", "../x", "..\\x", "a/b", "a\\b", "x.json", "C:", " x",
        ] {
            assert!(check_plan_id(bad).is_err(), "{bad}");
        }
        assert!(read_journal("../x").is_empty());
        assert!(load("../x").is_err());
        assert!(is_entry_name("000-node_modules") && is_entry_name("1234-x"));
        assert!(!is_entry_name("journal.json") && !is_entry_name("12-x") && !is_entry_name("000"));
    }

    #[test]
    fn plan_code_is_last_six() {
        let p = Plan {
            id: "20261018-a1b2c3".into(),
            created: 0,
            items: vec![],
            skipped: vec![],
            hints: vec![],
            warnings: vec![],
        };
        assert_eq!(p.code(), "a1b2c3");
    }

    #[test]
    fn plan_warnings_survive_json_round_trip_and_old_plans_load() {
        let report = Report {
            warnings: vec!["fixture scan warning".into()],
            ..Report::default()
        };
        let plan = make_plan(&report, &PlanOptions::default());
        let value = plan_to_json(&plan);
        let loaded = plan_from_json(&value).unwrap();
        assert_eq!(loaded.warnings, report.warnings);
        assert!(render_plan(&loaded, None).contains("WARNINGS\n  - fixture scan warning\n"));
        let Value::Obj(mut fields) = value else {
            panic!("plan must be an object")
        };
        fields.retain(|(name, _)| name != "warnings");
        assert!(plan_from_json(&Value::Obj(fields))
            .unwrap()
            .warnings
            .is_empty());
    }

    #[test]
    fn nonempty_plan_output_keeps_its_body_when_warnings_are_added() {
        let mut plan = make_plan(&Report::default(), &PlanOptions::default());
        plan.items.push(cache_item(Path::new("fixture/cache")));
        let plain = render_plan(&plan, None);
        assert!(plain.contains("WOULD MOVE TO QUARANTINE (1 items, 1 B)"));
        assert!(!plain.contains("WARNINGS"));
        plan.warnings.push("fixture scan warning".into());
        let with_warnings = render_plan(&plan, None);
        assert_eq!(
            with_warnings.replace("\nWARNINGS\n  - fixture scan warning\n", ""),
            plain
        );
    }
}
