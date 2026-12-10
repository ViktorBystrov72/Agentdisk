//! Compare saved scan reports without consulting or changing the filesystem.

use crate::{json::Value, scan, size, util};
use std::collections::BTreeMap;

const TOTALS: &[(&str, &str)] = &[
    ("free_bytes", "Free space"),
    ("total_bytes", "Disk capacity"),
    ("agent_user_data_bytes", "Agent user data"),
    ("agent_regenerable_bytes", "Regenerable agent data"),
    ("agent_other_bytes", "Other agent data"),
    ("worktree_bytes", "Worktrees"),
    ("worktree_reclaimable_bytes", "Reclaimable in worktrees"),
    ("project_build_bytes", "Project build folders"),
    (
        "project_build_reclaimable_bytes",
        "Reclaimable in project builds",
    ),
];

#[derive(Clone, Copy)]
struct Amount {
    before: Option<u64>,
    after: Option<u64>,
}

impl Amount {
    fn delta(self) -> Option<i128> {
        Some(i128::from(self.after?) - i128::from(self.before?))
    }

    fn formatted_delta(self) -> String {
        match self.delta() {
            None => "unknown".into(),
            Some(0) => "0 B".into(),
            Some(n) => format!(
                "{}{}",
                if n < 0 { "-" } else { "+" },
                size::human(n.unsigned_abs() as u64)
            ),
        }
    }

    fn json(self) -> Value {
        Value::obj(vec![
            ("before_bytes", self.before.into()),
            ("after_bytes", self.after.into()),
            (
                "delta_bytes",
                self.delta()
                    .map_or(Value::Null, |delta| Value::Num(delta as f64)),
            ),
        ])
    }
}

struct Item {
    kind: &'static str,
    label: String,
    path: String,
    bytes: u64,
}

type Key = (&'static str, String, String, String);

fn text<'a>(v: &'a Value, k: &str) -> Result<&'a str, String> {
    v.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing scan item field '{k}'"))
}

fn items(snapshot: &Value) -> Result<BTreeMap<Key, Item>, String> {
    let mut result = BTreeMap::new();
    for (section, kind) in [
        ("agents", "agent"),
        ("worktrees", "worktree"),
        ("build_folders", "build-folder"),
    ] {
        let entries = snapshot
            .get(section)
            .and_then(Value::as_arr)
            .ok_or_else(|| format!("expected scan array '{section}'"))?;
        for item in entries {
            if kind == "agent" && item.get("nested").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let path = text(item, "path")?;
            // Removed paths cannot be canonicalized. Both snapshots already contain scan paths.
            let mut normalized = path.replace('\\', "/");
            if cfg!(any(windows, target_os = "macos")) {
                normalized = normalized.to_lowercase();
            }
            let (adapter, what, label) = match kind {
                "agent" => {
                    let adapter = text(item, "adapter")?;
                    let what = text(item, "what")?;
                    let agent = text(item, "agent")?;
                    (adapter, what, format!("{agent} {what}"))
                }
                "worktree" => ("", "", format!("{} worktree", text(item, "agent")?)),
                _ => ("", "", text(item, "folder")?.to_owned()),
            };
            let bytes = item
                .get("totals")
                .and_then(|v| v.get("allocated_bytes"))
                .and_then(Value::as_u64)
                .ok_or_else(|| format!("missing allocated_bytes for '{path}'"))?;
            result.insert(
                (kind, adapter.into(), what.into(), normalized),
                Item {
                    kind,
                    label,
                    path: path.into(),
                    bytes,
                },
            );
        }
    }
    Ok(result)
}

type ItemChange = (Item, &'static str, Amount);

pub struct Changes {
    since: u64,
    now: u64,
    totals: Vec<Amount>,
    items: Vec<ItemChange>,
}

/// Compare a saved scan with a fresh scan using the existing JSON format.
pub fn compare(before: &Value, after: &Value) -> Result<Changes, String> {
    let generated = |v: &Value| {
        if v.get("schema_version").and_then(Value::as_f64) != Some(scan::SCHEMA_VERSION as f64) {
            return Err(format!(
                "expected a scan with schema_version {}",
                scan::SCHEMA_VERSION
            ));
        }
        v.get("generated")
            .and_then(Value::as_u64)
            .ok_or_else(|| "missing scan timestamp 'generated'".to_string())
    };
    let since = generated(before)?;
    let now = generated(after)?;
    let summary = |v: &Value, field: &str| -> Result<Option<u64>, String> {
        let value = v.get("summary").and_then(|s| s.get(field));
        if matches!(value, Some(Value::Null)) && matches!(field, "free_bytes" | "total_bytes") {
            return Ok(None);
        }
        value
            .and_then(Value::as_u64)
            .map(Some)
            .ok_or_else(|| format!("missing byte count for '{field}'"))
    };
    let mut totals = Vec::new();
    for &(field, _) in TOTALS {
        totals.push(Amount {
            before: summary(before, field)?,
            after: summary(after, field)?,
        });
    }
    let mut old = items(before)?;
    let mut changes = Vec::new();
    for (key, item) in items(after)? {
        let previous = old.remove(&key);
        let status = match &previous {
            None => "new",
            Some(prev) if prev.bytes == item.bytes => continue,
            Some(prev) if prev.bytes < item.bytes => "grown",
            Some(_) => "shrunk",
        };
        let amount = Amount {
            before: Some(previous.map_or(0, |i| i.bytes)),
            after: Some(item.bytes),
        };
        changes.push((item, status, amount));
    }
    for item in old.into_values() {
        let amount = Amount {
            before: Some(item.bytes),
            after: Some(0),
        };
        changes.push((item, "gone", amount));
    }
    changes.sort_by_key(|(_, _, amount)| {
        std::cmp::Reverse(amount.delta().unwrap_or(0).unsigned_abs())
    });
    changes.truncate(10);
    Ok(Changes {
        since,
        now,
        totals,
        items: changes,
    })
}

impl Changes {
    pub fn to_json(&self) -> Value {
        let totals = TOTALS
            .iter()
            .zip(&self.totals)
            .map(|((key, _), amount)| (*key, amount.json()))
            .collect();
        let items_json = |items: &[ItemChange]| {
            items
                .iter()
                .map(|(item, status, amount)| {
                    Value::obj(vec![
                        ("kind", item.kind.into()),
                        ("label", item.label.as_str().into()),
                        ("path", item.path.as_str().into()),
                        ("status", (*status).into()),
                        ("bytes", amount.json()),
                    ])
                })
                .collect::<Vec<_>>()
        };
        Value::obj(vec![
            ("since", self.since.into()),
            ("summary", Value::obj(totals)),
            ("items", items_json(&self.items).into()),
        ])
    }

    pub fn render(&self, full_paths: bool) -> String {
        let age = if self.since > self.now {
            "newer than this scan".to_string()
        } else {
            match (self.now - self.since) / 86_400 {
                0 => "less than a day ago".into(),
                1 => "1 day ago".into(),
                n => format!("{n} days ago"),
            }
        };
        let mut out = format!("\nCHANGES since {} ({age})\n", util::date(self.since));
        let show = |n: Option<u64>| n.map(size::human).unwrap_or_else(|| "unknown".into());
        let totals = TOTALS
            .iter()
            .zip(&self.totals)
            .map(|((_, label), a)| {
                vec![
                    label.to_string(),
                    show(a.before),
                    show(a.after),
                    a.formatted_delta(),
                ]
            })
            .collect::<Vec<_>>();
        out.push_str(&util::table(
            &["Summary", "Before", "Now", "Change"],
            &totals,
            &[1, 2, 3],
        ));
        let rows = |items: &[ItemChange]| {
            items
                .iter()
                .map(|(i, status, a)| {
                    vec![
                        status.to_string(),
                        i.label.clone(),
                        a.formatted_delta(),
                        if full_paths {
                            i.path.clone()
                        } else {
                            util::short_path(&i.path, 60)
                        },
                    ]
                })
                .collect::<Vec<_>>()
        };
        if self.items.is_empty() {
            out.push_str("\nNo measured item size changes.\n");
        } else {
            out.push('\n');
            out.push_str(&util::table(
                &["Status", "Item", "Change", "Path"],
                &rows(&self.items),
                &[2],
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(agents: Vec<Value>) -> Value {
        let mut report = scan::to_json(&scan::Report::default());
        if let Value::Obj(fields) = &mut report {
            fields.iter_mut().find(|(k, _)| k == "agents").unwrap().1 = agents.into();
        }
        report
    }

    fn agent(path: &str, bytes: u64, nested: bool) -> Value {
        Value::obj(vec![
            ("adapter", "example".into()),
            ("agent", "Example".into()),
            ("what", "cache".into()),
            ("path", path.into()),
            ("nested", nested.into()),
            (
                "totals",
                Value::obj(vec![("allocated_bytes", bytes.into())]),
            ),
        ])
    }

    #[test]
    fn match_both_path_separators_and_rank_new_gone_and_grown_items() {
        let old = snapshot(vec![
            agent(r"C:\data\kept", 10, false),
            agent("gone", 13, false),
            agent("smaller", 4, false),
            agent("hidden", 999, true),
        ]);
        let new = snapshot(vec![
            agent("C:/data/kept", 40, false),
            agent("added", 20, false),
            agent("smaller", 2, false),
            agent("hidden", 9999, true),
        ]);
        let delta = compare(&old, &new).unwrap();
        let states: Vec<_> = delta
            .items
            .iter()
            .map(|(_, state, amount)| (*state, amount.delta().unwrap()))
            .collect();
        assert_eq!(
            states,
            [("grown", 30), ("new", 20), ("gone", -13), ("shrunk", -2)]
        );
        let json = delta.to_json();
        assert_eq!(json.get("items").unwrap().as_arr().unwrap().len(), 4);
        assert_eq!(
            json.get("summary")
                .unwrap()
                .get("free_bytes")
                .unwrap()
                .get("delta_bytes"),
            Some(&Value::Null)
        );
    }

    #[test]
    fn limits_the_list_after_sorting_and_preserves_zero_byte_new_items() {
        let previous = snapshot(vec![]);
        let new = snapshot(
            (0..12)
                .map(|i| agent(&format!("item{i}"), i, false))
                .collect(),
        );
        let delta = compare(&previous, &new).unwrap();
        assert_eq!(delta.items.len(), 10);
        assert_eq!(delta.items[0].0.bytes, 11);
        assert_eq!(delta.items[9].0.bytes, 2);
        let only_zero = snapshot(vec![agent("empty", 0, false)]);
        assert_eq!(compare(&previous, &only_zero).unwrap().items[0].1, "new");
    }
}
