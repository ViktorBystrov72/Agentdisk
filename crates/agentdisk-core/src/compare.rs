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
            ("before_bytes", self.before.map(i128::from).into()),
            ("after_bytes", self.after.map(i128::from).into()),
            ("delta_bytes", self.delta().into()),
        ])
    }
}

struct Item {
    kind: &'static str,
    label: String,
    path: String,
    bytes: Option<u64>,
}

type Key = (&'static str, String, String, String);

fn text<'a>(v: &'a Value, k: &str) -> Result<&'a str, String> {
    v.get(k)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing scan item field '{k}'"))
}

const PRECISION_NOTE: &str = "Some byte counts in the previous scan may have been rounded by its JSON writer. Their exact changes are unknown.";

#[derive(Default)]
struct ByteReader {
    legacy: bool,
    rounded: bool,
}

impl ByteReader {
    fn read(&mut self, v: Option<&Value>, field: &str) -> Result<Option<u64>, String> {
        let n = match v {
            Some(Value::Unsigned(n)) => i128::from(*n),
            Some(Value::Int(n)) => *n,
            _ => return Err(format!("expected an unsigned byte count for {field}")),
        };
        if self.legacy && n >= (1i128 << 53) {
            // Test the spelling emitted by the old writer. Its largest value can even
            // print above u64::MAX. Such a snapshot cannot identify the original count.
            let closest = u64::try_from(n).unwrap_or(u64::MAX);
            let float = closest as f64;
            let center = float as u64;
            if Value::from(center).to_string() == n.to_string() {
                let same_float = |neighbor: u64| neighbor as f64 == float;
                if center.checked_sub(1).is_some_and(same_float)
                    || center.checked_add(1).is_some_and(same_float)
                {
                    self.rounded = true;
                    return Ok(None);
                }
                return Ok(Some(center));
            }
        }
        u64::try_from(n)
            .map(Some)
            .map_err(|_| format!("byte count out of range for {field}"))
    }
}

fn items(snapshot: &Value, reader: &mut ByteReader) -> Result<BTreeMap<Key, Item>, String> {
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
            let bytes = reader.read(
                item.get("totals").and_then(|v| v.get("allocated_bytes")),
                path,
            )?;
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
    rounded: bool,
    unranked: Vec<ItemChange>,
    items: Vec<ItemChange>,
}

/// Compare a previous scan with a fresh one. Older scans have no precision
/// marker and may have rounded large values in their JSON output.
pub fn compare(before: &Value, after: &Value) -> Result<Changes, String> {
    let legacy = before
        .get("changes")
        .and_then(|v| v.get("snapshot_byte_counts"))
        .and_then(Value::as_str)
        != Some("exact");
    let mut old_reader = ByteReader {
        legacy,
        rounded: false,
    };
    let mut new_reader = ByteReader::default();
    let generated = |v: &Value| {
        if v.get("schema_version").and_then(Value::as_exact_u64) != Some(scan::SCHEMA_VERSION) {
            return Err(format!(
                "expected a scan with schema_version {}",
                scan::SCHEMA_VERSION
            ));
        }
        v.get("generated")
            .and_then(Value::as_exact_u64)
            .ok_or_else(|| "missing scan timestamp 'generated'".to_string())
    };
    let since = generated(before)?;
    let now = generated(after)?;
    let summary =
        |v: &Value, field: &str, reader: &mut ByteReader| -> Result<Option<u64>, String> {
            let value = v.get("summary").and_then(|s| s.get(field));
            if matches!(value, Some(Value::Null)) && matches!(field, "free_bytes" | "total_bytes") {
                return Ok(None);
            }
            reader.read(value, field)
        };
    let mut totals = Vec::new();
    for &(field, _) in TOTALS {
        totals.push(Amount {
            before: summary(before, field, &mut old_reader)?,
            after: summary(after, field, &mut new_reader)?,
        });
    }
    let mut old = items(before, &mut old_reader)?;
    let mut unranked = Vec::new();
    let mut changes = Vec::new();
    for (key, item) in items(after, &mut new_reader)? {
        let previous = old.remove(&key);
        let status = match &previous {
            None => "new",
            Some(prev) if prev.bytes.is_none() => {
                let amount = Amount {
                    before: None,
                    after: item.bytes,
                };
                unranked.push((item, "unknown", amount));
                continue;
            }
            Some(prev) if prev.bytes == item.bytes => continue,
            Some(prev) if prev.bytes < item.bytes => "grown",
            Some(_) => "shrunk",
        };
        let amount = Amount {
            before: previous.map_or(Some(0), |i| i.bytes),
            after: item.bytes,
        };
        changes.push((item, status, amount));
    }
    for item in old.into_values() {
        let amount = Amount {
            before: item.bytes,
            after: Some(0),
        };
        if item.bytes.is_none() {
            unranked.push((item, "gone", amount));
        } else {
            changes.push((item, "gone", amount));
        }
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
        rounded: old_reader.rounded,
        unranked,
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
        let mut result = vec![
            ("snapshot_byte_counts", "exact".into()),
            ("since", self.since.into()),
            ("summary", Value::obj(totals)),
            ("items", items_json(&self.items).into()),
        ];
        if self.rounded {
            result.push(("warning", PRECISION_NOTE.into()));
            result.push(("unranked_items", items_json(&self.unranked).into()));
        }
        Value::obj(result)
    }

    pub fn render(&self) -> String {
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
        if self.rounded {
            out.push_str(&format!("\n{PRECISION_NOTE}\n"));
        }
        let rows = |items: &[ItemChange]| {
            items
                .iter()
                .map(|(i, status, a)| {
                    vec![
                        status.to_string(),
                        i.label.clone(),
                        a.formatted_delta(),
                        util::short_path(&i.path, 60),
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
        if !self.unranked.is_empty() {
            out.push_str("\nItems with an unknown size change:\n");
            out.push_str(&util::table(
                &["Status", "Item", "Change", "Path"],
                &rows(&self.unranked),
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
    fn large_byte_counts_and_signed_deltas_remain_exact_in_json() {
        use crate::json;
        let make = |bytes: u64| {
            let mut report = snapshot(vec![agent("large", bytes, false)]);
            if let Value::Obj(fields) = &mut report {
                let (_, Value::Obj(totals)) =
                    fields.iter_mut().find(|(k, _)| k == "summary").unwrap()
                else {
                    unreachable!()
                };
                totals
                    .iter_mut()
                    .find(|(k, _)| k == "agent_regenerable_bytes")
                    .unwrap()
                    .1 = bytes.into();
            }
            report.use_exact_integers();
            if let Value::Obj(fields) = &mut report {
                fields.push((
                    "changes".into(),
                    Value::obj(vec![("snapshot_byte_counts", "exact".into())]),
                ));
            }
            json::parse(&report.to_string()).unwrap()
        };
        let boundary = 1u64 << 53;
        for (before, after, expected) in [
            (1, boundary + 2, "9007199254740993"),
            (boundary + 2, 1, "-9007199254740993"),
            (boundary, boundary + 1, "1"),
            (boundary + 1, boundary, "-1"),
            (u64::MAX, 0, "-18446744073709551615"),
        ] {
            let comparison = compare(&make(before), &make(after)).unwrap();
            let json = comparison.to_json();
            let item = &json.get("items").unwrap().as_arr().unwrap()[0];
            let total = json
                .get("summary")
                .unwrap()
                .get("agent_regenerable_bytes")
                .unwrap();
            for value in [item.get("bytes").unwrap(), total] {
                assert_eq!(
                    value.get("before_bytes").unwrap().to_string(),
                    before.to_string()
                );
                assert_eq!(
                    value.get("after_bytes").unwrap().to_string(),
                    after.to_string()
                );
                assert_eq!(value.get("delta_bytes").unwrap().to_string(), expected);
            }
        }
    }

    #[test]
    fn accepts_rounded_legacy_counts_and_marks_their_deltas_unknown() {
        use crate::json;
        for (actual, old_spelling) in [
            (18014398509483008, "18014398509483010"),
            (u64::MAX, "18446744073709552000"),
        ] {
            let mut report = scan::Report {
                disk: Some((actual, actual)),
                ..scan::Report::default()
            };
            report.generated = 123;
            let live = scan::to_json(&report);
            let old = live.pretty();
            assert!(old.contains(old_spelling), "{old}");
            let parsed = json::parse(&old).unwrap();
            let change = compare(&parsed, &live).unwrap().to_json();
            let free = change.get("summary").unwrap().get("free_bytes").unwrap();
            assert_eq!(free.get("delta_bytes"), Some(&Value::Null));
            assert_eq!(
                free.get("after_bytes").unwrap().to_string(),
                actual.to_string()
            );
            assert!(change.get("warning").is_some());

            let Value::Obj(mut marked) = live.clone() else {
                unreachable!()
            };
            marked.push(("changes".into(), change));
            let mut next = Value::Obj(marked);
            next.use_exact_integers();
            let parsed = json::parse(&next.pretty()).unwrap();
            let change = compare(&parsed, &live).unwrap().to_json();
            let free = change.get("summary").unwrap().get("free_bytes").unwrap();
            assert_eq!(free.get("delta_bytes").unwrap().to_string(), "0");
            assert!(change.get("warning").is_none());
        }
    }

    #[test]
    fn ranks_unique_legacy_counts_and_reports_unranked_removals() {
        use crate::json;
        let limit = 1u64 << 53;
        // Both neighboring integers round away from limit + 2.
        let old = snapshot(vec![
            agent("unique", limit + 2, false),
            agent("gone", limit, false),
        ]);
        let saved = json::parse(&old.pretty()).unwrap();
        let changes = compare(&saved, &snapshot(vec![agent("unique", 1, false)])).unwrap();
        assert_eq!(changes.items.len(), 1);
        assert_eq!(changes.items[0].2.delta(), Some(-9007199254740993));
        let output = changes.to_json();
        let removed = &output.get("unranked_items").unwrap().as_arr().unwrap()[0];
        assert_eq!(removed.get("status").unwrap().as_str(), Some("gone"));
        assert_eq!(removed.get("path").unwrap().as_str(), Some("gone"));
        assert_eq!(
            removed.get("bytes").unwrap().get("delta_bytes"),
            Some(&Value::Null)
        );
        assert!(changes
            .render()
            .contains("Items with an unknown size change"));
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
        assert_eq!(delta.items[0].0.bytes, Some(11));
        assert_eq!(delta.items[9].0.bytes, Some(2));
        let only_zero = snapshot(vec![agent("empty", 0, false)]);
        assert_eq!(compare(&previous, &only_zero).unwrap().items[0].1, "new");
    }
}
