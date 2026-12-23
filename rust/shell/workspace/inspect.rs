use super::discovery::RepoEntry;
use super::git::tracked_files;
use crate::json::Value;
use crate::state::{redaction, secure};
use crate::text::Text;
use std::fs;
use std::path::Path;

fn collect_local_workspace_files(root: &Path, cur: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 6 || out.len() >= 1500 {
        return;
    }
    let Ok(rd) = fs::read_dir(cur) else {
        return;
    };
    let mut entries = rd.flatten().map(|e| e.path()).collect::<Vec<_>>();
    entries.sort();
    for p in entries {
        if out.len() >= 1500 {
            break;
        }
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if matches!(
            name,
            ".git"
                | "node_modules"
                | "target"
                | "bin"
                | "obj"
                | "dist"
                | "vendor"
                | "TestResults"
                | ".vs"
                | ".idea"
        ) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if secure::linked(&meta) {
            continue;
        }
        if meta.is_dir() {
            collect_local_workspace_files(root, &p, depth + 1, out);
        } else if meta.is_file() {
            if let Ok(rel) = p.strip_prefix(root) {
                out.push(rel.display().to_string().replace('\\', "/"));
            }
        }
    }
}

struct RepositoryFiles {
    tracked_files: Vec<String>,
    src_count: usize,
    test_count: usize,
    workflow_files: Vec<String>,
    manifests: Vec<String>,
}

impl RepositoryFiles {
    fn read(repo: &RepoEntry) -> Self {
        let root = Path::new(&repo.path);
        let mut tracked_files = tracked_files(root);
        if tracked_files.is_empty() {
            collect_local_workspace_files(root, root, 0, &mut tracked_files);
        }
        let mut src_count = 0_usize;
        let mut test_count = 0_usize;
        let mut workflow_files = Vec::new();
        let mut manifests = Vec::new();
        for f in &tracked_files {
            let lower = f.to_lowercase();
            let file_name = Path::new(f)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(f)
                .to_lowercase();

            if lower.starts_with(".github/workflows/")
                && (lower.ends_with(".yml") || lower.ends_with(".yaml"))
            {
                workflow_files.push(f.clone());
            }

            let is_source_ext = source_file(&lower);
            if lower.contains("test")
                || lower.starts_with("tests/")
                || lower.starts_with("__tests__/")
                || lower.ends_with(".spec.ts")
                || lower.ends_with(".spec.js")
                || lower.ends_with(".test.ts")
                || lower.ends_with(".test.js")
                || lower.ends_with("tests.cs")
            {
                test_count += 1;
            } else if is_source_ext {
                src_count += 1;
            }
            if matches!(
                file_name.as_str(),
                "barberlytics.slnx"
                    | "directory.build.props"
                    | "directory.build.targets"
                    | "directory.packages.props"
                    | "global.json"
                    | "cargo.toml"
                    | "composer.json"
                    | "package.json"
                    | "tsconfig.json"
                    | "dockerfile"
                    | "docker-compose.yml"
                    | "phpunit.xml"
                    | "jest.config.js"
                    | ".eslintrc.js"
                    | ".editorconfig"
                    | "sonar-project.properties"
                    | "agent-policy.yml"
            ) && !lower.contains('/')
            {
                manifests.push(f.clone());
            }
        }
        Self {
            tracked_files,
            src_count,
            test_count,
            workflow_files,
            manifests,
        }
    }

    fn append_metrics(&self, report: &mut String) {
        let Self {
            tracked_files,
            src_count,
            test_count,
            workflow_files,
            manifests,
        } = self;
        let workflows = if workflow_files.is_empty() {
            "none".to_owned()
        } else {
            workflow_files
                .iter()
                .map(|wf| wf.strip_prefix(".github/workflows/").unwrap_or(wf))
                .collect::<Vec<_>>()
                .join(", ")
        };
        report.push_str(&format!(
            "- **Metrics**: {} total tracked files | {src_count} source files | {test_count} test files | {} CI/CD workflows (`{workflows}`)\n",
            tracked_files.len(),
            workflow_files.len()
        ));
        report.push_str(&format!(
            "- **Root Manifests & Tooling Configs**: {}\n",
            if manifests.is_empty() {
                "none".to_owned()
            } else {
                manifests.join(", ")
            }
        ));
    }

    fn append_findings(&self, repo_path: &Path, report: &mut String) {
        let tracked_files = &self.tracked_files;
        let workflow_files = &self.workflow_files;
        let src_count = self.src_count;
        let test_count = self.test_count;
        let mut comment_policy_checked = 0_usize;
        let mut comment_policy_violations = Vec::new();
        let mut security_findings = Vec::new();
        let mut sdlc_findings = Vec::new();
        let mut doc_files = Vec::new();
        for f in tracked_files {
            let lower = f.to_lowercase();
            let file_name = Path::new(f)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(f)
                .to_lowercase();
            if source_file(&lower) && comment_policy_checked < 200 {
                let full_p = repo_path.join(f);
                if let Ok(raw_src) = fs::read_to_string(&full_p) {
                    comment_policy_checked += 1;
                    for (line_idx, line) in raw_src.lines().enumerate() {
                        let tline = line.trim();
                        if tline.starts_with("//") {
                            let lcl = tline.to_lowercase();
                            let is_copyright = line_idx <= 6
                                && (lcl.contains("copyright")
                                    || lcl.contains("author:")
                                    || lcl.contains("spdx-license")
                                    || lcl.contains("all rights reserved")
                                    || lcl.contains("proprietary"));
                            if !is_copyright && comment_policy_violations.len() < 12 {
                                comment_policy_violations.push(format!(
                                    "`{f}:{}` (`{}`)",
                                    line_idx + 1,
                                    tline
                                ));
                            }
                        }
                    }
                }
            }

            if (file_name == ".env" || file_name.starts_with(".env."))
                && !matches!(
                    file_name.as_str(),
                    ".env.example" | ".env.sample" | ".env.template"
                )
            {
                security_findings.push(format!(
                    "CRITICAL: Tracked environment configuration file `{f}` committed to Git repository"
                ));
            }
            if (file_name.contains("firebase-adminsdk")
                || (file_name.ends_with(".json")
                    && (file_name.contains("-dev-")
                        || file_name.contains("service-account")
                        || file_name.contains("credentials"))))
                && !lower.starts_with("vendor/")
            {
                security_findings.push(format!(
                    "CRITICAL: Tracked cloud/service-account credential JSON `{f}` committed to Git repository"
                ));
            }
            if matches!(
                Path::new(&file_name).extension().and_then(|e| e.to_str()),
                Some("pem" | "key" | "pfx" | "p12")
            ) {
                security_findings.push(format!(
                    "CRITICAL: Tracked private key or certificate `{f}` committed to Git repository"
                ));
            }
            if file_name.ends_with(".sql")
                && !lower.contains("migrations")
                && !lower.contains("schema")
            {
                security_findings.push(format!(
                    "HIGH: Tracked SQL database dump `{f}` in repository (risk of PII/credential exposure)"
                ));
            }
            if file_name == "composer.phar" || file_name.ends_with(".phar") {
                sdlc_findings.push(format!(
                    "MEDIUM: Tracked binary executable archive `{f}` committed to source control"
                ));
            }
            if file_name.contains(".backup")
                || file_name.ends_with(".bak")
                || file_name.contains("_backup.")
            {
                sdlc_findings.push(format!(
                    "LOW/SDLC: Tracked backup artifact `{f}` committed to source control"
                ));
            }
            if (lower.starts_with("docs/") || lower.starts_with("architecture/"))
                && lower.ends_with(".md")
                && doc_files.len() < 16
            {
                doc_files.push(f.clone());
            }
        }

        let has_yarn = tracked_files.iter().any(|f| f == "yarn.lock");
        let has_npm = tracked_files.iter().any(|f| f == "package-lock.json");
        if has_yarn && has_npm {
            sdlc_findings.push(
                "MEDIUM: Both `yarn.lock` and `package-lock.json` are tracked in Git, causing non-deterministic dependency resolution".to_owned(),
            );
        }
        if workflow_files.is_empty() {
            sdlc_findings.push(
                "HIGH: No GitHub Actions workflows (`.github/workflows/*.yml`) found in repository"
                    .to_owned(),
            );
        }
        if !tracked_files.iter().any(|f| {
            f.eq_ignore_ascii_case("SECURITY.md") || f.eq_ignore_ascii_case("docs/Security-Scan.md")
        }) {
            sdlc_findings.push(
                "MEDIUM: No `SECURITY.md` or security scan policy document tracked".to_owned(),
            );
        }
        if !tracked_files.iter().any(|f| {
            f.eq_ignore_ascii_case(".github/dependabot.yml")
                || f.eq_ignore_ascii_case(".github/renovate.json")
        }) {
            sdlc_findings.push(
                "MEDIUM: No automated dependency vulnerability scanner (`.github/dependabot.yml` or Renovate) configured".to_owned(),
            );
        }
        if !tracked_files.iter().any(|f| {
            f.eq_ignore_ascii_case(".github/CODEOWNERS")
                || f.eq_ignore_ascii_case("CODEOWNERS")
                || f.eq_ignore_ascii_case("agent-policy.yml")
        }) {
            sdlc_findings.push(
                "LOW/SDLC: No `CODEOWNERS` or `agent-policy.yml` review/ownership enforcement file present".to_owned(),
            );
        }
        if src_count > 10 && test_count == 0 {
            sdlc_findings.push(format!(
                "HIGH: {src_count} source files tracked with 0 automated test files"
            ));
        } else if src_count > 20 && test_count * 5 < src_count {
            sdlc_findings.push(format!(
                "MEDIUM: Low automated test ratio ({test_count} test files vs {src_count} source files)"
            ));
        }
        if !doc_files.is_empty() {
            report.push_str(&format!(
                "- **Architecture & Engineering Docs**: {}\n",
                doc_files.join(", ")
            ));
        }

        if security_findings.is_empty() {
            report.push_str("- **Automated Secret/File Hygiene Scan**: PASS (no tracked `.env.*`, credential JSONs, private keys, or SQL dumps detected)\n");
        } else {
            report.push_str("- **Automated Secret/File Hygiene Findings**:\n");
            for finding in &security_findings {
                report.push_str(&format!("  - {finding}\n"));
            }
        }
        if !sdlc_findings.is_empty() {
            report.push_str("- **Automated SDLC, Quality & Governance Findings**:\n");
            for finding in &sdlc_findings {
                report.push_str(&format!("  - {finding}\n"));
            }
        }
        if comment_policy_checked > 0 {
            if comment_policy_violations.is_empty() {
                report.push_str(&format!(
                    "- **No-Comment Policy Audit (Copyright Header Only)**: PASS ({comment_policy_checked} source files verified; 0 inline non-copyright `//` comments found)\n"
                ));
            } else {
                report.push_str(&format!(
                    "- **No-Comment Policy Audit (Copyright Header Only)**: {} violation(s) across {comment_policy_checked} inspected source files: {}\n",
                    comment_policy_violations.len(),
                    comment_policy_violations.join(", ")
                ));
            }
        }
    }
}

fn source_file(lower: &str) -> bool {
    lower.ends_with(".cs")
        || lower.ends_with(".rs")
        || lower.ends_with(".php")
        || lower.ends_with(".ts")
        || lower.ends_with(".tsx")
        || lower.ends_with(".js")
        || lower.ends_with(".jsx")
        || lower.ends_with(".py")
}

fn append_identity(repo: &RepoEntry, report: &mut String) {
    report.push_str(&format!(
        "### Repository: `{}` (`{}`)\n",
        repo.name, repo.path
    ));
    report.push_str(&format!(
        "- **Kind**: {} | **Branch**: `{}` | **Working Tree State**: {} | **Last Modified**: `{}`\n",
        repo.kind, repo.branch, repo.state, repo.modified_utc
    ));
}

pub(in crate::shell) fn repository_overview(root: &Path) -> String {
    let repo = super::discovery::inspect_git_repo(root, false);
    let mut summary = String::new();
    append_identity(&repo, &mut summary);
    RepositoryFiles::read(&repo).append_metrics(&mut summary);
    summary
        .lines()
        .map(|l| l.trim_start_matches("### ").replacen("- ", "• ", 1))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn deep_inspect_repositories(
    targets: &[RepoEntry],
    env: &Value,
    api_key_env: Option<&str>,
) -> String {
    let mut redaction_cfg = redaction::Config {
        environment: env.clone(),
        ..redaction::Config::default()
    };
    if let Some(k) = api_key_env {
        redaction_cfg.api_key_env = Text::from(k);
    }
    let _ = redaction_cfg.validate();

    let redact_str = |s: &str| -> String {
        redaction::evidence(&Text::from(s), &redaction_cfg)
            .to_utf8()
            .unwrap_or_else(|_| String::new())
    };

    let read_safe_excerpt =
        |file_path: &Path, max_lines: usize, max_chars: usize| -> Option<String> {
            let meta = fs::symlink_metadata(file_path).ok()?;
            if !meta.is_file() || secure::linked(&meta) || meta.len() > 262_144 {
                return None;
            }
            let raw = fs::read_to_string(file_path).ok()?;
            let redacted = redact_str(&raw);
            let lines = redacted
                .lines()
                .take(max_lines)
                .collect::<Vec<_>>()
                .join("\n");
            let clipped: String = lines.chars().take(max_chars).collect();
            Some(clipped)
        };

    let mut report = String::new();
    for repo in targets.iter().take(8) {
        let repo_path = Path::new(&repo.path);
        if !repo_path.is_dir() {
            continue;
        }

        append_identity(repo, &mut report);
        report.push_str(&format!(
            "- **Remote**: `{}` | **Latest Commit**: {}\n",
            repo.remote, repo.last_commit
        ));

        let files = RepositoryFiles::read(repo);
        files.append_metrics(&mut report);
        files.append_findings(repo_path, &mut report);
        for key_doc in [
            "AGENTS.md",
            "README.md",
            "Barberlytics.slnx",
            "Directory.Build.props",
            "Directory.Build.targets",
            "Directory.Packages.props",
            "composer.json",
            "package.json",
            "quality/Barberlytics-Quality-Summary.md",
            "security/Barberlytics-Security-Attribution.md",
            "architecture/Barberlytics-System-Architecture.md",
            "architecture/NET-Migration-Plan.md",
            "docs/migration-ledger.md",
            "docs/controller-inventory.md",
            "docs/api-contract.md",
            "docs/open-questions.md",
            "docs/standards/module-seams.md",
            "docs/standards/testing-and-coverage.md",
            "docs/operations/production-readiness.md",
            "docs/cutover-runbook.md",
            "tools/AGENTS.addendum.md",
            "docs/Security-Scan.md",
            "docs/architecture.md",
            "docs/ci-cd.md",
            "docs/backlog-status.md",
        ] {
            let p = repo_path.join(key_doc);
            if let Some(excerpt) = read_safe_excerpt(&p, 28, 1600) {
                if !excerpt.trim().is_empty() {
                    report.push_str(&format!(
                        "\n#### Excerpt: `{}/{key_doc}`\n```text\n{}\n```\n",
                        repo.name,
                        excerpt.trim()
                    ));
                }
            }
        }
        for wf in files.workflow_files.iter().take(3) {
            let p = repo_path.join(wf);
            if let Some(excerpt) = read_safe_excerpt(&p, 24, 1200) {
                if !excerpt.trim().is_empty() {
                    report.push_str(&format!(
                        "\n#### CI/CD Workflow Excerpt: `{}/{wf}`\n```yaml\n{}\n```\n",
                        repo.name,
                        excerpt.trim()
                    ));
                }
            }
        }
        report.push('\n');
    }
    report
}
