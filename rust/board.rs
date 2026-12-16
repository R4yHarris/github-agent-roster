use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::Path;
use std::process::Command;

use crate::json::Value;
use crate::text::Text;
use crate::{Error, domain};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardColumn {
    Backlog,
    Ready,
    InProgress,
    InReview,
    Done,
    Blocked,
}

impl BoardColumn {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Backlog => "Backlog",
            Self::Ready => "Ready",
            Self::InProgress => "In Progress",
            Self::InReview => "In Review",
            Self::Done => "Done",
            Self::Blocked => "Blocked",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, Error> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "backlog" => Ok(Self::Backlog),
            "ready" | "todo" => Ok(Self::Ready),
            "in progress" | "in_progress" | "inprogress" => Ok(Self::InProgress),
            "in review" | "in_review" | "inreview" => Ok(Self::InReview),
            "done" => Ok(Self::Done),
            "blocked" => Ok(Self::Blocked),
            other => Err(Error::type_error(format!(
                "Unsupported board column '{other}'; use Backlog, Ready, In Progress, In Review, Done, or Blocked"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubTask {
    pub id: String,
    pub title: String,
    pub ask: String,
    pub files_allowed: Vec<String>,
    pub acceptance_checks: Vec<String>,
    pub depends_on: Vec<String>,
    pub difficulty: u8,
    pub issue_number: Option<u64>,
    pub board_column: BoardColumn,
}

impl SubTask {
    pub fn to_value(&self) -> Value {
        let mut fields = vec![
            ("id", Value::string(&self.id)),
            ("title", Value::string(&self.title)),
            ("ask", Value::string(&self.ask)),
            (
                "files_allowed",
                Value::Array(
                    self.files_allowed
                        .iter()
                        .map(|s| Value::string(s))
                        .collect(),
                ),
            ),
            (
                "acceptance_checks",
                Value::Array(
                    self.acceptance_checks
                        .iter()
                        .map(|s| Value::string(s))
                        .collect(),
                ),
            ),
            (
                "depends_on",
                Value::Array(self.depends_on.iter().map(|s| Value::string(s)).collect()),
            ),
            ("difficulty", Value::Number(f64::from(self.difficulty))),
            ("board_column", Value::string(self.board_column.as_str())),
        ];
        if let Some(num) = self.issue_number {
            fields.push(("issue_number", Value::Number(num as f64)));
        }
        Value::object(fields)
    }

    pub fn from_value(value: &Value) -> Result<Self, Error> {
        let id = req_str(value, "id")?;
        let title = req_str(value, "title")?;
        let ask = req_str(value, "ask")?;
        let files_allowed = str_list(value, "files_allowed")?;
        let acceptance_checks = str_list(value, "acceptance_checks")?;
        let depends_on = str_list(value, "depends_on")?;
        let difficulty = domain::safe_integer(value.get("difficulty"))
            .and_then(|n| u8::try_from(n).ok())
            .unwrap_or(2);
        let issue_number = domain::safe_integer(value.get("issue_number"));
        let board_column = match value
            .get("board_column")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
        {
            Some(col) => BoardColumn::parse(&col)?,
            None if depends_on.is_empty() => BoardColumn::Ready,
            None => BoardColumn::Blocked,
        };
        Ok(Self {
            id,
            title,
            ask,
            files_allowed,
            acceptance_checks,
            depends_on,
            difficulty,
            issue_number,
            board_column,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecompositionPlan {
    pub epic_title: String,
    pub epic_issue: Option<u64>,
    pub project_ref: Option<String>,
    pub tasks: Vec<SubTask>,
}

impl DecompositionPlan {
    pub fn to_value(&self) -> Result<Value, Error> {
        let waves = topological_waves(self)?;
        let mut fields = vec![
            ("epic_title", Value::string(&self.epic_title)),
            (
                "epic_issue",
                self.epic_issue
                    .map_or(Value::Null, |n| Value::Number(n as f64)),
            ),
            (
                "project_ref",
                self.project_ref
                    .as_deref()
                    .map_or(Value::Null, Value::string),
            ),
            (
                "waves",
                Value::Array(
                    waves
                        .into_iter()
                        .map(|w| Value::Array(w.into_iter().map(|id| Value::string(&id)).collect()))
                        .collect(),
                ),
            ),
            (
                "tasks",
                Value::Array(self.tasks.iter().map(SubTask::to_value).collect()),
            ),
        ];
        fields.push((
            "max_parallel_width",
            Value::Number(
                topological_waves(self)?
                    .iter()
                    .map(Vec::len)
                    .max()
                    .unwrap_or(0) as f64,
            ),
        ));
        Ok(Value::object(fields))
    }

    pub fn from_value(value: &Value) -> Result<Self, Error> {
        let epic_title = req_str(value, "epic_title")?;
        let epic_issue = domain::safe_integer(value.get("epic_issue"));
        let project_ref = value
            .get("project_ref")
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .filter(|s| !s.trim().is_empty());
        let raw_tasks = value
            .get("tasks")
            .and_then(domain::items)
            .ok_or_else(|| Error::type_error("Decomposition plan requires a tasks array"))?;
        let mut tasks = Vec::with_capacity(raw_tasks.len());
        for entry in raw_tasks {
            tasks.push(SubTask::from_value(entry)?);
        }
        let plan = Self {
            epic_title,
            epic_issue,
            project_ref,
            tasks,
        };
        validate_decomposition_plan(&plan)?;
        Ok(plan)
    }
}

fn req_str(value: &Value, key: &str) -> Result<String, Error> {
    value
        .get(key)
        .and_then(Value::as_string)
        .and_then(|t| t.to_utf8().ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::type_error(format!("Decomposition field '{key}' must be nonempty text"))
        })
}

fn str_list(value: &Value, key: &str) -> Result<Vec<String>, Error> {
    let Some(raw) = value.get(key) else {
        return Ok(Vec::new());
    };
    let items = domain::items(raw).ok_or_else(|| {
        Error::type_error(format!("Decomposition field '{key}' must be an array"))
    })?;
    let mut out = Vec::with_capacity(items.len());
    for entry in items {
        let s = entry
            .as_string()
            .and_then(|t| t.to_utf8().ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                Error::type_error(format!("Decomposition field '{key}' entries must be text"))
            })?;
        out.push(s);
    }
    Ok(out)
}

pub fn is_protected_governance_path(path: &str) -> bool {
    let norm = path.trim().replace('\\', "/").to_ascii_lowercase();
    let norm = norm.trim_start_matches("./");
    norm == "agent-policy.yml"
        || norm.ends_with("/agent-policy.yml")
        || norm.starts_with(".github/workflows/")
        || norm.contains("/.github/workflows/")
        || norm.starts_with("vendor/")
        || norm.contains("/vendor/")
        || norm == ".env"
        || norm.ends_with("/.env")
        || norm.ends_with(".pem")
        || norm.ends_with(".key")
}

pub fn validate_decomposition_plan(plan: &DecompositionPlan) -> Result<(), Error> {
    if plan.epic_title.trim().is_empty() {
        return Err(Error::type_error(
            "Decomposition epic_title must be nonempty",
        ));
    }
    if plan.tasks.is_empty() || plan.tasks.len() > 16 {
        return Err(Error::type_error(
            "Decomposition plan must contain between 1 and 16 sub-tasks",
        ));
    }
    let mut seen_ids = BTreeSet::new();
    for task in &plan.tasks {
        if task.id.trim().is_empty()
            || !task
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            return Err(Error::type_error(format!(
                "Sub-task ID '{}' must contain only ASCII alphanumeric, '-' or '_'",
                task.id
            )));
        }
        if !seen_ids.insert(task.id.clone()) {
            return Err(Error::type_error(format!(
                "Duplicate sub-task ID '{}'",
                task.id
            )));
        }
        if task.title.trim().is_empty() || task.ask.trim().is_empty() {
            return Err(Error::type_error(format!(
                "Sub-task '{}' requires nonempty title and ask",
                task.id
            )));
        }
        if !(1..=5).contains(&task.difficulty) {
            return Err(Error::type_error(format!(
                "Sub-task '{}' difficulty must be between 1 and 5",
                task.id
            )));
        }
        for file in &task.files_allowed {
            if is_protected_governance_path(file) {
                return Err(Error::new(
                    "ToolAccessError",
                    format!(
                        "Sub-task '{}' attempts to claim protected governance or secret path '{file}'",
                        task.id
                    ),
                )
                .coded("ROSTER_POLICY_DENIED"));
            }
        }
    }
    for task in &plan.tasks {
        for dep in &task.depends_on {
            if dep == &task.id {
                return Err(Error::type_error(format!(
                    "Sub-task '{}' cannot depend on itself",
                    task.id
                )));
            }
            if !seen_ids.contains(dep) {
                return Err(Error::type_error(format!(
                    "Sub-task '{}' depends on unknown sub-task '{dep}'",
                    task.id
                )));
            }
        }
    }
    let _ = topological_waves(plan)?;
    let reach = transitive_dependencies(plan);
    for i in 0..plan.tasks.len() {
        for j in (i + 1)..plan.tasks.len() {
            let a = &plan.tasks[i];
            let b = &plan.tasks[j];
            let ordered = reach.get(&a.id).is_some_and(|s| s.contains(&b.id))
                || reach.get(&b.id).is_some_and(|s| s.contains(&a.id));
            if ordered {
                continue;
            }
            let a_files: BTreeSet<String> = a
                .files_allowed
                .iter()
                .map(|f| f.replace('\\', "/"))
                .collect();
            for fb in &b.files_allowed {
                let norm_b = fb.replace('\\', "/");
                if a_files.contains(&norm_b) {
                    return Err(Error::type_error(format!(
                        "Concurrent sub-tasks '{}' and '{}' both claim '{}' without a dependency edge; add depends_on or split files_allowed",
                        a.id, b.id, norm_b
                    )));
                }
            }
        }
    }
    Ok(())
}

fn transitive_dependencies(plan: &DecompositionPlan) -> BTreeMap<String, BTreeSet<String>> {
    let direct: BTreeMap<&str, &[String]> = plan
        .tasks
        .iter()
        .map(|t| (t.id.as_str(), t.depends_on.as_slice()))
        .collect();
    let mut reach = BTreeMap::new();
    for task in &plan.tasks {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        for dep in &task.depends_on {
            queue.push_back(dep.as_str());
        }
        while let Some(cur) = queue.pop_front() {
            if visited.insert(cur.to_owned())
                && let Some(nexts) = direct.get(cur)
            {
                for nxt in *nexts {
                    queue.push_back(nxt.as_str());
                }
            }
        }
        reach.insert(task.id.clone(), visited);
    }
    reach
}

pub fn topological_waves(plan: &DecompositionPlan) -> Result<Vec<Vec<String>>, Error> {
    let mut in_deg: BTreeMap<String, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for t in &plan.tasks {
        in_deg.insert(t.id.clone(), t.depends_on.len());
        dependents.entry(t.id.clone()).or_default();
    }
    for t in &plan.tasks {
        for dep in &t.depends_on {
            dependents
                .entry(dep.clone())
                .or_default()
                .push(t.id.clone());
        }
    }
    let mut waves = Vec::new();
    let mut placed = 0_usize;
    loop {
        let ready: Vec<String> = plan
            .tasks
            .iter()
            .filter(|t| in_deg.get(&t.id) == Some(&0))
            .map(|t| t.id.clone())
            .collect();
        if ready.is_empty() {
            break;
        }
        for id in &ready {
            in_deg.remove(id);
            placed += 1;
            if let Some(children) = dependents.get(id) {
                for child in children {
                    if let Some(deg) = in_deg.get_mut(child) {
                        *deg = deg.saturating_sub(1);
                    }
                }
            }
        }
        waves.push(ready);
    }
    if placed != plan.tasks.len() {
        return Err(Error::type_error(
            "Decomposition plan contains a dependency cycle; task graph must be a DAG",
        ));
    }
    Ok(waves)
}

pub fn format_sub_issue_body(
    task: &SubTask,
    epic_issue: Option<u64>,
    dep_issues: &BTreeMap<String, u64>,
) -> String {
    let mut out = String::new();
    if let Some(epic) = epic_issue {
        out.push_str(&format!("Parent #{epic} remains open.\n\n"));
    }
    if !task.depends_on.is_empty() {
        let refs: Vec<String> = task
            .depends_on
            .iter()
            .map(|d| {
                dep_issues
                    .get(d)
                    .map_or_else(|| d.clone(), |num| format!("#{num}"))
            })
            .collect();
        out.push_str(&format!("Depends on: {}\n\n", refs.join(", ")));
    }
    out.push_str("## Task\n\n");
    out.push_str(&task.ask);
    out.push_str("\n\n");
    if !task.files_allowed.is_empty() {
        out.push_str("## Files allowed\n\n");
        for f in &task.files_allowed {
            out.push_str(&format!("- `{f}`\n"));
        }
        out.push('\n');
    }
    if !task.acceptance_checks.is_empty() {
        out.push_str("## Acceptance checks\n\n");
        for (idx, chk) in task.acceptance_checks.iter().enumerate() {
            out.push_str(&format!("{}. {chk}\n", idx + 1));
        }
        out.push('\n');
    }
    out.push_str(&format!(
        "## Task metadata\n\n- Sub-task ID: `{}`\n- Difficulty: `{}`\n- Initial board status: `{}`\n",
        task.id,
        task.difficulty,
        task.board_column.as_str()
    ));
    out
}

pub fn decompose_markdown_epic(
    markdown: &str,
    epic_issue: Option<u64>,
    project_ref: Option<String>,
) -> Result<DecompositionPlan, Error> {
    let mut epic_title = String::new();
    let mut tasks = Vec::new();
    let mut current: Option<SubTask> = None;

    let flush = |cur: &mut Option<SubTask>, list: &mut Vec<SubTask>| {
        if let Some(mut task) = cur.take() {
            task.ask = task.ask.trim().to_owned();
            if task.ask.is_empty() {
                task.ask = task.title.clone();
            }
            task.board_column = if task.depends_on.is_empty() {
                BoardColumn::Ready
            } else {
                BoardColumn::Blocked
            };
            list.push(task);
        }
    };

    for raw_line in markdown.lines() {
        let line = raw_line.trim();
        if let Some(h1) = line.strip_prefix("# ")
            && epic_title.is_empty()
        {
            epic_title = h1.trim().to_owned();
            continue;
        }
        if let Some(rest) = line.strip_prefix("## Task:") {
            flush(&mut current, &mut tasks);
            let rest = rest.trim();
            let (id, title) = match rest.split_once('|') {
                Some((a, b)) => (a.trim().to_owned(), b.trim().to_owned()),
                None => (format!("task-{}", tasks.len() + 1), rest.to_owned()),
            };
            current = Some(SubTask {
                id,
                title,
                ask: String::new(),
                files_allowed: Vec::new(),
                acceptance_checks: Vec::new(),
                depends_on: Vec::new(),
                difficulty: 3,
                issue_number: None,
                board_column: BoardColumn::Ready,
            });
            continue;
        }
        if let Some(task) = current.as_mut() {
            if let Some(files) = line.strip_prefix("Files:") {
                for f in files.split(',') {
                    let clean = f.trim().trim_matches('`');
                    if !clean.is_empty() {
                        task.files_allowed.push(clean.to_owned());
                    }
                }
            } else if let Some(deps) = line.strip_prefix("Depends:") {
                for d in deps.split(',') {
                    let clean = d.trim().trim_matches('`');
                    if !clean.is_empty() && !clean.eq_ignore_ascii_case("none") {
                        task.depends_on.push(clean.to_owned());
                    }
                }
            } else if let Some(diff) = line.strip_prefix("Difficulty:") {
                if let Ok(n) = diff.trim().parse::<u8>() {
                    task.difficulty = n;
                }
            } else if let Some(chk) = line.strip_prefix("Check:") {
                let clean = chk.trim();
                if !clean.is_empty() {
                    task.acceptance_checks.push(clean.to_owned());
                }
            } else if !line.is_empty() {
                if !task.ask.is_empty() {
                    task.ask.push('\n');
                }
                task.ask.push_str(raw_line.trim_end());
            }
        }
    }
    flush(&mut current, &mut tasks);

    if epic_title.is_empty() {
        epic_title = "Decomposed Epic".to_owned();
    }
    let plan = DecompositionPlan {
        epic_title,
        epic_issue,
        project_ref,
        tasks,
    };
    validate_decomposition_plan(&plan)?;
    Ok(plan)
}

pub fn load_plan_file(path: &Path) -> Result<DecompositionPlan, Error> {
    let raw = fs::read_to_string(path).map_err(|e| {
        Error::new(
            "Error",
            format!("Cannot read decomposition plan {}: {e}", path.display()),
        )
    })?;
    let trimmed = raw.trim_start();
    if trimmed.starts_with('{') {
        let val = crate::json::parse(&Text::from(raw.as_str()))?;
        DecompositionPlan::from_value(&val)
    } else {
        decompose_markdown_epic(&raw, None, None)
    }
}

pub fn sync_plan_to_github_board(
    plan: &mut DecompositionPlan,
    repo_slug: &str,
    project_owner: Option<&str>,
    project_number: Option<u64>,
    dry_run: bool,
) -> Result<Vec<String>, Error> {
    validate_decomposition_plan(plan)?;
    let mut actions = Vec::new();
    let mut created_numbers: BTreeMap<String, u64> = BTreeMap::new();
    let waves = topological_waves(plan)?;
    let task_index: BTreeMap<String, usize> = plan
        .tasks
        .iter()
        .enumerate()
        .map(|(i, t)| (t.id.clone(), i))
        .collect();
    for wave in waves {
        for task_id in wave {
            let idx = *task_index
                .get(&task_id)
                .ok_or_else(|| Error::type_error("Wave references unknown task"))?;
            let body = format_sub_issue_body(&plan.tasks[idx], plan.epic_issue, &created_numbers);
            let title = format!("[{}] {}", plan.tasks[idx].id, plan.tasks[idx].title);
            if dry_run {
                actions.push(format!(
                    "[dry-run] gh issue create --repo {repo_slug} --title \"{title}\" (column={})",
                    plan.tasks[idx].board_column.as_str()
                ));
                if let (Some(owner), Some(pnum)) = (project_owner, project_number) {
                    actions.push(format!(
                        "[dry-run] gh project item-add {pnum} --owner {owner} --url <issue-url> -> {}",
                        plan.tasks[idx].board_column.as_str()
                    ));
                }
                continue;
            }
            let out = Command::new("gh")
                .args([
                    "issue", "create", "--repo", repo_slug, "--title", &title, "--body", &body,
                ])
                .output()
                .map_err(|e| Error::new("Error", format!("Failed to invoke gh CLI: {e}")))?;
            if !out.status.success() {
                return Err(Error::new(
                    "GitHubIssueError",
                    format!(
                        "gh issue create failed for '{}': {}",
                        task_id,
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                ));
            }
            let url = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if let Some(num) = url
                .rsplit('/')
                .next()
                .and_then(|seg| seg.parse::<u64>().ok())
            {
                plan.tasks[idx].issue_number = Some(num);
                created_numbers.insert(task_id.clone(), num);
            }
            actions.push(format!("Created issue for {task_id}: {url}"));
            if let (Some(owner), Some(pnum)) = (project_owner, project_number) {
                let add = Command::new("gh")
                    .args([
                        "project",
                        "item-add",
                        &pnum.to_string(),
                        "--owner",
                        owner,
                        "--url",
                        &url,
                    ])
                    .output()
                    .map_err(|e| {
                        Error::new(
                            "Error",
                            format!("Failed to invoke gh project item-add: {e}"),
                        )
                    })?;
                if !add.status.success() {
                    return Err(Error::new(
                        "GitHubIssueError",
                        format!(
                            "gh project item-add failed for {url}: {}",
                            String::from_utf8_lossy(&add.stderr).trim()
                        ),
                    ));
                }
                actions.push(format!("Added {url} to GitHub Project {owner}/{pnum}"));
            }
        }
    }
    Ok(actions)
}

pub fn critical_path_scores(plan: &DecompositionPlan) -> BTreeMap<String, u32> {
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let diff_map: BTreeMap<&str, u32> = plan
        .tasks
        .iter()
        .map(|t| (t.id.as_str(), u32::from(t.difficulty)))
        .collect();
    for t in &plan.tasks {
        for dep in &t.depends_on {
            children
                .entry(dep.as_str())
                .or_default()
                .push(t.id.as_str());
        }
    }
    let mut memo: BTreeMap<String, u32> = BTreeMap::new();
    fn depth(
        id: &str,
        children: &BTreeMap<&str, Vec<&str>>,
        diff_map: &BTreeMap<&str, u32>,
        memo: &mut BTreeMap<String, u32>,
    ) -> u32 {
        if let Some(&v) = memo.get(id) {
            return v;
        }
        let own = diff_map.get(id).copied().unwrap_or(2) * 10;
        let child_max = children
            .get(id)
            .map(|cs| {
                cs.iter()
                    .map(|c| depth(c, children, diff_map, memo))
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let fanout_bonus = children.get(id).map_or(0, |cs| cs.len() as u32 * 5);
        let score = own + child_max + fanout_bonus;
        memo.insert(id.to_owned(), score);
        score
    }
    for t in &plan.tasks {
        let _ = depth(&t.id, &children, &diff_map, &mut memo);
    }
    memo
}

pub fn parse_llm_decomposition_json(
    raw: &str,
    epic_issue: Option<u64>,
    project_ref: Option<String>,
) -> Result<DecompositionPlan, Error> {
    let trimmed = raw.trim();
    let json_slice = if let Some(start) = trimmed.find('{')
        && let Some(end) = trimmed.rfind('}')
        && end >= start
    {
        &trimmed[start..=end]
    } else {
        trimmed
    };
    let val = crate::json::parse(&Text::from(json_slice))?;
    let mut plan = DecompositionPlan::from_value(&val)?;
    if epic_issue.is_some() {
        plan.epic_issue = epic_issue;
    }
    if project_ref.is_some() {
        plan.project_ref = project_ref;
    }
    validate_decomposition_plan(&plan)?;
    Ok(plan)
}

fn collect_repo_tree_hint(root: &Path) -> String {
    let mut entries = Vec::new();
    for subdir in [".", "src", "test", "tests", "lib", "rust"] {
        let dir = if subdir == "." {
            root.to_path_buf()
        } else {
            root.join(subdir)
        };
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten().take(40) {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.')
                || matches!(name.as_str(), "node_modules" | "target" | "vendor")
            {
                continue;
            }
            let rel = if subdir == "." {
                name
            } else {
                format!("{subdir}/{name}")
            };
            entries.push(rel);
        }
    }
    entries.sort();
    entries.dedup();
    entries.truncate(80);
    entries.join(", ")
}

pub async fn decompose_epic_with_llm(
    epic_ask: &str,
    repo_root: &Path,
    base_url: &str,
    model: &str,
    api_key: Option<&str>,
    epic_issue: Option<u64>,
    project_ref: Option<String>,
) -> Result<DecompositionPlan, Error> {
    let tree = collect_repo_tree_hint(repo_root);
    let system_prompt = "You are a principal software architect decomposing a software engineering Epic into an acyclic DAG of parallelizable sub-tasks for an autonomous multi-agent roster. Return ONLY strict JSON matching {\"epic_title\":\"...\",\"tasks\":[{\"id\":\"kebab-id\",\"title\":\"...\",\"ask\":\"detailed implementation instructions\",\"files_allowed\":[\"src/a.js\",\"test/a.test.js\"],\"acceptance_checks\":[\"check 1\"],\"depends_on\":[],\"difficulty\":3}]}. Rules: 2-8 tasks; IDs ASCII kebab-case; concurrent tasks without a depends_on edge MUST have strictly disjoint files_allowed; NEVER include .github/workflows/*, agent-policy.yml, vendor/*, .env, or *.pem; maximize Wave 1 parallelism and place integration/e2e tasks in later waves depending on foundation tasks.";
    let user_prompt = format!(
        "Repository layout: {tree}\n\nEpic request:\n{epic_ask}\n\nReturn ONLY the JSON decomposition plan."
    );
    let endpoint = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let mut messages = vec![
        Value::object(vec![
            ("role", Value::string("system")),
            ("content", Value::string(system_prompt)),
        ]),
        Value::object(vec![
            ("role", Value::string("user")),
            ("content", Value::string(&user_prompt)),
        ]),
    ];
    let mut last_err = Error::new("Error", "LLM decomposition did not produce a valid DAG");
    for _attempt in 0..2 {
        let mut req_fields = vec![
            ("model", Value::string(model)),
            ("temperature", Value::Number(0.1)),
            ("max_tokens", Value::Number(4096.0)),
            ("messages", Value::Array(messages.clone())),
        ];
        if model.to_ascii_lowercase().contains("deepseek") {
            req_fields.push(("reasoning_effort", Value::string("none")));
            req_fields.push((
                "chat_template_kwargs",
                Value::object(vec![("thinking", Value::Boolean(false))]),
            ));
        }
        let payload = Value::object(req_fields);
        let mut cmd = tokio::process::Command::new("curl");
        cmd.args([
            "-sS",
            "--max-time",
            "120",
            "-X",
            "POST",
            &endpoint,
            "-H",
            "Content-Type: application/json",
        ]);
        if let Some(key) = api_key
            && !key.trim().is_empty()
        {
            cmd.args(["-H", &format!("Authorization: Bearer {key}")]);
        }
        cmd.args(["-d", &payload.json()]);
        let out = cmd
            .output()
            .await
            .map_err(|e| Error::new("Error", format!("Failed to call LLM decomposer: {e}")))?;
        if !out.status.success() {
            return Err(Error::new(
                "Error",
                format!(
                    "LLM decomposer request failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }
        let body = String::from_utf8_lossy(&out.stdout).to_string();
        let parsed_resp = crate::json::parse(&Text::from(body.as_str()))?;
        let content = parsed_resp
            .get("choices")
            .and_then(domain::items)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(Value::as_string)
            .and_then(|t| t.to_utf8().ok())
            .ok_or_else(|| Error::new("Error", "LLM decomposer returned empty content"))?;
        match parse_llm_decomposition_json(&content, epic_issue, project_ref.clone()) {
            Ok(plan) => return Ok(plan),
            Err(err) => {
                messages.push(Value::object(vec![
                    ("role", Value::string("assistant")),
                    ("content", Value::string(&content)),
                ]));
                messages.push(Value::object(vec![
                    ("role", Value::string("user")),
                    (
                        "content",
                        Value::string(&format!(
                            "Validation failed: {}. Fix the JSON DAG so concurrent tasks have disjoint files_allowed, no cycles, and no protected paths. Return ONLY JSON.",
                            err.message
                        )),
                    ),
                ]));
                last_err = err;
            }
        }
    }
    Err(last_err)
}

pub fn transition_github_project_item(
    owner: &str,
    project_number: u64,
    item_id: &str,
    column: BoardColumn,
    dry_run: bool,
) -> Result<String, Error> {
    if dry_run {
        return Ok(format!(
            "[dry-run] gh project item-edit --id {item_id} --project {owner}/{project_number} -> Status={}",
            column.as_str()
        ));
    }
    let fields_out = Command::new("gh")
        .args([
            "project",
            "field-list",
            &project_number.to_string(),
            "--owner",
            owner,
            "--format",
            "json",
        ])
        .output()
        .map_err(|e| {
            Error::new(
                "Error",
                format!("Failed to invoke gh project field-list: {e}"),
            )
        })?;
    if !fields_out.status.success() {
        return Err(Error::new(
            "GitHubProjectError",
            format!(
                "gh project field-list failed: {}",
                String::from_utf8_lossy(&fields_out.stderr).trim()
            ),
        ));
    }
    let val = crate::json::parse(&Text::from(
        String::from_utf8_lossy(&fields_out.stdout).as_ref(),
    ))?;
    let status_field = val
        .get("fields")
        .and_then(domain::items)
        .and_then(|arr| {
            arr.iter().find(|f| {
                f.get("name")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .is_some_and(|n| n.eq_ignore_ascii_case("Status"))
            })
        })
        .ok_or_else(|| Error::new("GitHubProjectError", "Project has no Status field"))?;
    let field_id = req_str(status_field, "id")?;
    let option_id = status_field
        .get("options")
        .and_then(domain::items)
        .and_then(|opts| {
            opts.iter().find(|o| {
                o.get("name")
                    .and_then(Value::as_string)
                    .and_then(|t| t.to_utf8().ok())
                    .is_some_and(|n| n.eq_ignore_ascii_case(column.as_str()))
            })
        })
        .and_then(|o| req_str(o, "id").ok())
        .ok_or_else(|| {
            Error::new(
                "GitHubProjectError",
                format!("Project Status field has no option '{}'", column.as_str()),
            )
        })?;
    let edit_out = Command::new("gh")
        .args([
            "project",
            "item-edit",
            "--id",
            item_id,
            "--field-id",
            &field_id,
            "--single-select-option-id",
            &option_id,
        ])
        .output()
        .map_err(|e| {
            Error::new(
                "Error",
                format!("Failed to invoke gh project item-edit: {e}"),
            )
        })?;
    if !edit_out.status.success() {
        return Err(Error::new(
            "GitHubProjectError",
            format!(
                "gh project item-edit failed: {}",
                String::from_utf8_lossy(&edit_out.stderr).trim()
            ),
        ));
    }
    Ok(format!(
        "Moved project item {item_id} on {owner}/{project_number} -> {}",
        column.as_str()
    ))
}

pub fn format_plan_summary(plan: &DecompositionPlan) -> Result<String, Error> {
    let waves = topological_waves(plan)?;
    let mut out = format!(
        "=== Epic Decomposition DAG: {} ({} sub-task(s), {} wave(s)) ===\n",
        plan.epic_title,
        plan.tasks.len(),
        waves.len()
    );
    if let Some(epic) = plan.epic_issue {
        out.push_str(&format!("Parent Epic: #{epic} (remains open)\n"));
    }
    if let Some(ref proj) = plan.project_ref {
        out.push_str(&format!("GitHub Project: {proj}\n"));
    }
    let map: BTreeMap<&str, &SubTask> = plan.tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    for (w_idx, wave) in waves.iter().enumerate() {
        out.push_str(&format!(
            "\nWave {} ({} parallel agent slot(s)):\n",
            w_idx + 1,
            wave.len()
        ));
        for id in wave {
            if let Some(t) = map.get(id.as_str()) {
                let deps = if t.depends_on.is_empty() {
                    "none".to_owned()
                } else {
                    t.depends_on.join(", ")
                };
                out.push_str(&format!(
                    "  - [{}] {} (Diff {}, {} file(s), deps: {}, board: {})\n",
                    t.id,
                    t.title,
                    t.difficulty,
                    t.files_allowed.len(),
                    deps,
                    t.board_column.as_str()
                ));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_epic_md() -> &'static str {
        "# Rate-Limited Export Service\n\n\
## Task: rate-limiter | Token-bucket rate limiter module\n\
Files: src/rate_limiter.js, test/rate_limiter.test.js\n\
Difficulty: 2\n\
Check: Token bucket enforces per-key burst capacity and refills over time\n\
Implement a token-bucket rate limiter in src/rate_limiter.js with unit tests.\n\n\
## Task: csv-exporter | Deterministic CSV serializer\n\
Files: src/csv_exporter.js, test/csv_exporter.test.js\n\
Difficulty: 2\n\
Check: Escapes commas, quotes, and newlines per RFC 4180\n\
Implement RFC 4180 CSV serialization in src/csv_exporter.js with unit tests.\n\n\
## Task: audit-logger | Redacting audit log formatter\n\
Files: src/audit_logger.js, test/audit_logger.test.js\n\
Difficulty: 2\n\
Check: Masks token/password fields before formatting JSONL entries\n\
Implement redacting audit log formatter in src/audit_logger.js.\n\n\
## Task: export-endpoint | Integrated export pipeline\n\
Files: src/export_service.js, test/export_service.test.js\n\
Depends: rate-limiter, csv-exporter, audit-logger\n\
Difficulty: 4\n\
Check: Combines rate limiting, CSV serialization, and redacted audit logging end to end\n\
Wire rate_limiter, csv_exporter, and audit_logger into src/export_service.js.\n"
    }

    #[test]
    fn decomposes_markdown_epic_into_parallel_dag_waves_and_roundtrips_json() -> Result<(), Error> {
        let plan =
            decompose_markdown_epic(sample_epic_md(), Some(42), Some("R4yHarris/7".to_owned()))?;
        let waves = topological_waves(&plan)?;
        assert_eq!(waves.len(), 2);
        assert_eq!(
            waves[0],
            vec!["rate-limiter", "csv-exporter", "audit-logger"]
        );
        assert_eq!(waves[1], vec!["export-endpoint"]);
        assert_eq!(plan.tasks[0].board_column, BoardColumn::Ready);
        assert_eq!(plan.tasks[3].board_column, BoardColumn::Blocked);

        let json_val = plan.to_value()?;
        let reparsed = DecompositionPlan::from_value(&json_val)?;
        assert_eq!(reparsed.tasks.len(), 4);
        assert_eq!(reparsed.epic_issue, Some(42));

        let body = format_sub_issue_body(
            &plan.tasks[3],
            Some(42),
            &BTreeMap::from([("rate-limiter".to_owned(), 101)]),
        );
        assert!(body.contains("Parent #42 remains open."));
        assert!(!body.to_ascii_lowercase().contains("closes #42"));
        assert!(body.contains("Depends on: #101"));
        Ok(())
    }

    #[test]
    fn rejects_overlapping_files_between_concurrent_siblings_and_cycles() {
        let overlapping = "# Overlap\n\
## Task: a | First\nFiles: src/shared.js\nImplement A\n\
## Task: b | Second\nFiles: src/shared.js\nImplement B\n";
        assert!(decompose_markdown_epic(overlapping, None, None).is_err());

        let cyclic = "# Cycle\n\
## Task: a | First\nFiles: src/a.js\nDepends: b\nImplement A\n\
## Task: b | Second\nFiles: src/b.js\nDepends: a\nImplement B\n";
        assert!(decompose_markdown_epic(cyclic, None, None).is_err());

        let hostile = "# Hostile\n\
## Task: bad | Edit CI\nFiles: .github/workflows/ci.yml\nModify workflow\n";
        let err = decompose_markdown_epic(hostile, None, None);
        assert!(err.is_err());
    }

    #[test]
    fn critical_path_ranks_bottleneck_roots_highest_and_parses_fenced_llm_json() -> Result<(), Error>
    {
        let fenced = "```json\n{\"epic_title\":\"Gateway\",\"tasks\":[\
{\"id\":\"core\",\"title\":\"Core\",\"ask\":\"Build core\",\"files_allowed\":[\"src/core.js\"],\"acceptance_checks\":[\"works\"],\"depends_on\":[],\"difficulty\":3},\
{\"id\":\"leaf\",\"title\":\"Leaf\",\"ask\":\"Build leaf\",\"files_allowed\":[\"src/leaf.js\"],\"acceptance_checks\":[\"works\"],\"depends_on\":[],\"difficulty\":2},\
{\"id\":\"mid\",\"title\":\"Mid\",\"ask\":\"Build mid\",\"files_allowed\":[\"src/mid.js\"],\"acceptance_checks\":[\"works\"],\"depends_on\":[\"core\"],\"difficulty\":4},\
{\"id\":\"top\",\"title\":\"Top\",\"ask\":\"Build top\",\"files_allowed\":[\"src/top.js\"],\"acceptance_checks\":[\"works\"],\"depends_on\":[\"mid\"],\"difficulty\":4}\
]}\n```";
        let plan = parse_llm_decomposition_json(fenced, Some(77), Some("R4yHarris/9".to_owned()))?;
        let scores = critical_path_scores(&plan);
        assert!(
            scores.get("core").copied().unwrap_or(0) > scores.get("leaf").copied().unwrap_or(0)
        );
        let dry =
            transition_github_project_item("R4yHarris", 9, "PVTI_1", BoardColumn::InReview, true)?;
        assert!(dry.contains("Status=In Review"));
        Ok(())
    }
}
