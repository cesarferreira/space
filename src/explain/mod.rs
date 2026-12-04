use crate::model::StorageReport;
use anyhow::{Result, bail};
pub fn render(r: &StorageReport, q: &str) -> Result<String> {
    let ql = q.to_lowercase();
    let m = r.hidden_mounts.iter().find(|m| {
        m.target.to_string_lossy().to_lowercase() == ql
            || m.filesystem.to_lowercase() == ql
            || m.target.to_string_lossy().to_lowercase().contains(&ql)
    });
    if let Some(m) = m {
        let name = match m.filesystem.as_str() {
            "tmpfs" => "Temporary memory filesystem",
            "overlay" => "Docker overlay",
            "devfs" | "devtmpfs" => "Device filesystem",
            _ => m.hidden_reason.as_deref().unwrap_or("Derived mount"),
        };
        return Ok(format!(
            "{name}\n\nType\n  {}\n\nBacked by\n  {}\n\nIndependent disk\n  No\n\nWhy it exists\n  This mount is provided by the operating system.\n\nDisk usage\n  Its capacity is not counted as an additional disk.\n",
            m.hidden_reason.as_deref().unwrap_or("derived mount"),
            m.backing_storage_id
                .as_deref()
                .unwrap_or("memory or system storage")
        ));
    }
    if ql == "tmpfs" {
        return Ok("Temporary memory filesystem\n\nIndependent disk\n  No\n\nWhy it exists\n  tmpfs stores temporary data in memory and is commonly mounted by Linux.\n\nDisk usage\n  Its capacity is not counted as an additional disk.\n".into());
    }
    bail!("No mount or category matches '{q}'")
}

/// Explain a known folder category, such as `gradle`, `trash`, or `developer`.
/// Returns `None` when no rule matches `query`.
pub fn category(
    rules: &[crate::classify::Rule],
    query: &str,
    top: usize,
    deadline: Option<std::time::Instant>,
) -> Option<String> {
    category_with_progress(rules, query, top, deadline, &|_, _| {})
}

pub(crate) fn category_with_progress(
    rules: &[crate::classify::Rule],
    query: &str,
    top: usize,
    deadline: Option<std::time::Instant>,
    on_finished: &(impl Fn(&crate::classify::Rule, Option<&crate::model::Estimate>) + Sync),
) -> Option<String> {
    use crate::{
        classify::slug,
        output::terminal::format_estimate,
        scan::{largest_entries, measure_with_progress, merge},
    };
    let wanted = slug(query);
    let matching: Vec<usize> = (0..rules.len())
        .filter(|&i| rules[i].slug() == wanted || slug(rules[i].category) == wanted)
        .collect();
    if matching.is_empty() {
        return None;
    }
    let sizes: std::collections::BTreeMap<usize, crate::model::Estimate> =
        measure_with_progress(rules, &matching, deadline, on_finished)
            .into_iter()
            .collect();

    let mut names: Vec<&str> = vec![];
    for &i in &matching {
        if !names.contains(&rules[i].name) {
            names.push(rules[i].name);
        }
    }
    let mut out = String::new();
    for name in names {
        let group: Vec<usize> = matching
            .iter()
            .copied()
            .filter(|&i| rules[i].name == name)
            .collect();
        let rule = &rules[group[0]];
        let found: Vec<usize> = group
            .iter()
            .copied()
            .filter(|i| sizes.contains_key(i))
            .collect();
        let total = found
            .iter()
            .fold(crate::model::Estimate::exact(0), |sum, i| {
                merge(&sum, &sizes[i])
            });
        let size = if found.is_empty() {
            "not found".to_string()
        } else {
            format_estimate(&total)
        };
        if !out.is_empty() {
            out.push_str("\n────\n\n");
        }
        out.push_str(&format!(
            "{name}  {size}\n{} · {}\n\nLocation\n",
            rule.category,
            rule.reclaimability.label()
        ));
        for &i in group.iter().take(10) {
            match sizes.get(&i) {
                Some(e) if group.len() > 1 => out.push_str(&format!(
                    "  {}  {}\n",
                    rules[i].path.display(),
                    format_estimate(e)
                )),
                Some(_) => out.push_str(&format!("  {}\n", rules[i].path.display())),
                None => out.push_str(&format!("  {} (not found)\n", rules[i].path.display())),
            }
        }
        if group.len() > 10 {
            out.push_str(&format!("  … and {} more\n", group.len() - 10));
        }
        out.push_str(&format!(
            "\nWhat it is\n  {}\n\nSafe to delete?\n  {}\n",
            rule.what, rule.safety
        ));
        if let [only] = found.as_slice() {
            let entries = largest_entries(&rules[*only].path, top, deadline);
            if !entries.is_empty() {
                out.push_str("\nLargest entries\n");
                let width = entries
                    .iter()
                    .map(|(p, _)| {
                        p.file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .chars()
                            .count()
                    })
                    .max()
                    .unwrap_or(0)
                    .min(40);
                for (path, estimate) in entries {
                    let file = path.file_name().unwrap_or_default().to_string_lossy();
                    out.push_str(&format!(
                        "  {file:<width$}  {}\n",
                        format_estimate(&estimate)
                    ));
                }
            }
        }
        out.push_str(&format!(
            "\nClean up\n  {}\n",
            rule.clean_hint()
                .unwrap_or_else(|| "space does not clean this automatically.".into())
        ));
    }
    Some(out)
}

/// Analyze a folder: its size, the volume it lives on, and its largest entries.
/// Entries that are known folders (such as a Cargo `target`) are tagged with what they are.
pub fn path(
    report: &crate::model::StorageReport,
    rules: &[crate::classify::Rule],
    path: &std::path::Path,
    top: usize,
    deadline: Option<std::time::Instant>,
) -> Result<String> {
    use crate::{
        classify::project_rule,
        output::terminal::{format_bytes, format_estimate},
        scan::{disk_usage, largest_entries, merge, project_kind},
    };
    let meta = std::fs::metadata(path)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
    let color = crate::output::terminal::detect_options().color;
    let paint = |code: &str, text: String| {
        if color {
            format!("\u{1b}[{code}m{text}\u{1b}[0m")
        } else {
            text
        }
    };
    let tag = |p: &std::path::Path| {
        let rule = rules
            .iter()
            .find(|r| r.path == p)
            .cloned()
            .or_else(|| project_kind(p).map(|kind| project_rule(p.to_path_buf(), kind)))?;
        let hint = rule
            .clean_hint()
            .map(|h| format!(" · {h}"))
            .unwrap_or_default();
        Some(format!(
            "{} · {}{hint}",
            rule.name,
            rule.reclaimability.label()
        ))
    };

    let (total, entries) = if meta.is_dir() {
        std::fs::read_dir(path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
        let entries = largest_entries(path, usize::MAX, deadline);
        let total = entries
            .iter()
            .fold(crate::model::Estimate::exact(0), |sum, (_, e)| {
                merge(&sum, e)
            });
        (total, entries)
    } else {
        (crate::model::Estimate::exact(disk_usage(&meta)), vec![])
    };

    let mut out = format!(
        "{}  {}\n",
        paint("1;36", path.display().to_string()),
        paint("1;33", format_estimate(&total))
    );
    if let Some(t) = tag(path) {
        out.push_str(&format!("{}\n", paint("35", t)));
    }
    if let Some(i) = crate::scan::owning_volume_index(report, path) {
        let v = &report.storage[i];
        let share = if v.used_bytes == 0 {
            0.0
        } else {
            total.bytes as f64 * 100.0 / v.used_bytes as f64
        };
        out.push_str(&format!(
            "{} of the {} used on {}\n",
            paint("32", format!("{share:.1}%")),
            format_bytes(v.used_bytes),
            paint("1", v.name.clone())
        ));
    }
    if !entries.is_empty() {
        out.push_str(&format!("\n{}\n", paint("1;4", "Largest entries".into())));
        let shown = &entries[..entries.len().min(top)];
        let name = |p: &std::path::Path| {
            let mut n = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if p.is_dir() && !p.is_symlink() {
                n.push('/');
            }
            n
        };
        let width = shown
            .iter()
            .map(|(p, _)| name(p).chars().count())
            .max()
            .unwrap_or(0)
            .min(40);
        let size_width = shown
            .iter()
            .map(|(_, e)| format_estimate(e).chars().count())
            .max()
            .unwrap_or(0);
        for (p, e) in shown {
            let label = format!(
                "{:<width$}",
                crate::output::terminal::truncate(&name(p), width)
            );
            let label = paint(
                if label.trim_end().ends_with('/') {
                    "34"
                } else {
                    "0"
                },
                label,
            );
            let line = format!(
                "  {label}  {}  {}",
                paint("33", format!("{:>size_width$}", format_estimate(e))),
                tag(p).map(|t| paint("35", t)).unwrap_or_default()
            );
            out.push_str(line.trim_end());
            out.push('\n');
        }
        if entries.len() > shown.len() {
            out.push_str(&format!("  … and {} more\n", entries.len() - shown.len()));
        }
    }
    if total.inaccessible_paths > 0 {
        out.push_str(&format!(
            "\n{} folders could not be read; sizes are lower bounds.\n",
            total.inaccessible_paths
        ));
    } else if total.timed_out {
        out.push_str("\nThe scan timed out; sizes are lower bounds. Raise --scan-timeout.\n");
    }
    Ok(out)
}
