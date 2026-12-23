use super::git::tracked_files;
use crate::json::Value;
use crate::state::secure;
use std::fs;
use std::path::Path;
use std::process::Command as StdCommand;

pub fn normalize_and_validate_allowed_files(repo_root: &Path, proposed: &[String]) -> Vec<String> {
    let tracked = tracked_files(repo_root);
    let repo_name = repo_root.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let prefix = format!("{repo_name}/");
    let mut out = Vec::new();
    for raw in proposed {
        let mut cleaned = raw.trim().trim_matches(['"', '\'', '`']).replace('\\', "/");
        if let Some(stripped) = cleaned.strip_prefix("./") {
            cleaned = stripped.to_owned();
        }
        if !repo_name.is_empty()
            && cleaned.len() > prefix.len()
            && cleaned
                .get(..prefix.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(&prefix))
        {
            cleaned.drain(..prefix.len());
        }
        let valid_opt = crate::planning::task::allowed_file(&Value::string(&cleaned))
            .ok()
            .filter(|v| {
                !crate::planning::forbidden_read(v) && !crate::execution::policy::managed(v)
            });
        if let Some(ref valid) = valid_opt {
            if !out.contains(valid) && (tracked.contains(valid) || repo_root.join(valid).is_file())
            {
                out.push(valid.clone());
                continue;
            }
        }
        let base_lower = Path::new(&cleaned)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&cleaned)
            .to_lowercase();
        if let Some(found) = tracked.iter().find(|t| {
            Path::new(t)
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(&base_lower))
        }) {
            if let Ok(valid) = crate::planning::task::allowed_file(&Value::string(found)) {
                if !out.contains(&valid) {
                    out.push(valid);
                    continue;
                }
            }
        }
        if tracked.is_empty() && !cleaned.contains('/') {
            let mut matched_sub = None;
            for sub in ["rust", "src", "docs", "tests", "scripts"] {
                let candidate_rel = format!("{sub}/{cleaned}");
                if repo_root.join(&candidate_rel).is_file() {
                    if let Ok(valid) =
                        crate::planning::task::allowed_file(&Value::string(&candidate_rel))
                    {
                        matched_sub = Some(valid);
                        break;
                    }
                }
            }
            if let Some(valid) = matched_sub {
                if !out.contains(&valid) {
                    out.push(valid);
                    continue;
                }
            }
        }
        if let Some(valid) = valid_opt {
            if !out.contains(&valid) {
                out.push(valid);
            }
        }
    }
    out.into_iter().take(8).collect()
}

pub(in crate::shell) fn discover_and_rank_issue_code_files(
    root: &Path,
    text: &str,
    raw_inferred: &[String],
) -> Vec<String> {
    let is_code_ext = |f: &str| {
        f.ends_with(".rs")
            || f.ends_with(".py")
            || f.ends_with(".mjs")
            || f.ends_with(".js")
            || f.ends_with(".ts")
            || f.ends_with(".cs")
    };
    let code_inferred = raw_inferred
        .iter()
        .filter(|f| is_code_ext(f) && root.join(f).is_file())
        .cloned()
        .collect::<Vec<_>>();
    if (1..=4).contains(&code_inferred.len()) && !raw_inferred.iter().any(|f| f.ends_with(".txt")) {
        return code_inferred;
    }
    let mut scores: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for cf in &code_inferred {
        let mut s = 4_i64;
        if text.contains(&format!("{cf}:")) {
            s += 8;
        }
        if cf.contains("/chatml.rs")
            || cf.contains("/protocol/")
            || cf.contains("/contract.rs")
            || cf.contains("/cache.rs")
            || cf.contains("package_cache.rs")
        {
            s -= 6;
        }
        scores.insert(cf.clone(), s);
    }
    let mut symbols = Vec::new();
    let stop = [
        "true", "false", "null", "None", "Some", "Self", "Result", "Error", "String", "Value",
        "flare", "inspect", "json", "cargo", "test", "python3", "curl", "http", "data", "type",
        "object", "boolean", "integer", "string", "array", "main",
    ];
    if let Ok(bt_re) = regex_lite::Regex::new(r"`([^`\n]{3,80})`") {
        if let Ok(id_re) = regex_lite::Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]{3,48})\b") {
            for cap in bt_re.captures_iter(text) {
                let span = cap.get(1).map_or("", |m| m.as_str());
                for id_cap in id_re.captures_iter(span) {
                    let sym = id_cap.get(1).map_or("", |m| m.as_str());
                    if !stop.contains(&sym) && !symbols.iter().any(|s| s == sym) {
                        symbols.push(sym.to_owned());
                    }
                }
            }
        }
    }
    if let Ok(code_id_re) = regex_lite::Regex::new(
        r"\b([A-Z][a-z0-9]+(?:[A-Z][a-z0-9]+)+|[a-z][a-z0-9]*(?:_[a-z0-9]+)+)\b",
    ) {
        for cap in code_id_re.captures_iter(text) {
            let sym = cap.get(1).map_or("", |m| m.as_str());
            if !stop.contains(&sym) && !symbols.iter().any(|s| s == sym) {
                symbols.push(sym.to_owned());
            }
        }
    }
    let lower_text = text.to_lowercase();
    let wants_inspection = lower_text.contains("inspect") || lower_text.contains("describe");
    let root_s = root.display().to_string();
    for sym in symbols.iter().take(12) {
        if let Ok(out) = StdCommand::new("git")
            .args([
                "-C",
                &root_s,
                "grep",
                "-l",
                "--fixed-strings",
                sym,
                "--",
                "*.rs",
                "*.py",
                "*.mjs",
                "*.js",
                "*.ts",
            ])
            .output()
        {
            if out.status.success() {
                let matched_files: Vec<String> = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|l| {
                        !l.is_empty()
                            && !l.contains("/examples/")
                            && !l.contains("/benches/")
                            && !l.ends_with("_pb2.py")
                    })
                    .map(str::to_owned)
                    .collect();
                if matched_files.len() <= 25 {
                    for mf in matched_files {
                        let mut bonus = if mf.contains("/src/")
                            || mf.starts_with("src/")
                            || (!mf.starts_with("tests/") && !mf.starts_with("docs/"))
                        {
                            3_i64
                        } else {
                            1_i64
                        };
                        if wants_inspection
                            && (mf.ends_with("runtime_package/protection.rs")
                                || mf.ends_with("runtime_package/describe.rs"))
                        {
                            bonus += 4;
                        }
                        *scores.entry(mf).or_insert(0) += bonus;
                    }
                }
            }
        }
    }
    let mut ranked: Vec<(String, i64)> = scores.into_iter().filter(|(_, sc)| *sc > 0).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.len().cmp(&b.0.len())));
    ranked.into_iter().take(2).map(|(f, _)| f).collect()
}

pub(in crate::shell) fn auto_discover_question_files(root: &Path, question: &str) -> Vec<String> {
    let mut selected = Vec::new();
    let lower_q = question.to_lowercase();
    let candidates = [
        "README.md",
        "Cargo.toml",
        "package.json",
        "AGENTS.md",
        "docs/FEATURE_SPEC.md",
        "docs/INSTALL.md",
        "docs/RUST.md",
        "src/index.mjs",
        "src/index.js",
        "src/main.rs",
        "rust/lib.rs",
        "rust/main.rs",
    ];
    for cand in candidates {
        let p = root.join(cand);
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.is_file() && !secure::linked(&meta) && meta.len() <= 65_536 {
                let fname = Path::new(cand)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(cand)
                    .to_lowercase();
                if lower_q.contains(&fname) || selected.len() < 4 {
                    selected.push(cand.to_owned());
                }
            }
        }
        if selected.len() >= 6 {
            break;
        }
    }
    if selected.is_empty() {
        if let Ok(rd) = fs::read_dir(root) {
            let mut entries = rd.flatten().map(|e| e.path()).collect::<Vec<_>>();
            entries.sort();
            for p in entries {
                let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if name.starts_with('.')
                    || crate::planning::forbidden_read(name)
                    || crate::execution::policy::managed(name)
                {
                    continue;
                }
                if let Ok(meta) = fs::symlink_metadata(&p) {
                    if meta.is_file()
                        && !secure::linked(&meta)
                        && meta.len() <= 65_536
                        && crate::execution::policy::scope_expansion_file(name)
                    {
                        selected.push(name.to_owned());
                        if selected.len() >= 6 {
                            break;
                        }
                    }
                }
            }
        }
    }
    selected
}
