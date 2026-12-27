use crate::json::Value;

pub fn nlp_agent_tool_definitions() -> Value {
    let make_tool = |name: &str, desc: &str, props: Vec<(&str, Value)>, req: &[&str]| -> Value {
        Value::object(vec![
            ("type", Value::string("function")),
            (
                "function",
                Value::object(vec![
                    ("name", Value::string(name)),
                    ("description", Value::string(desc)),
                    (
                        "parameters",
                        Value::object(vec![
                            ("type", Value::string("object")),
                            ("properties", Value::object(props)),
                            (
                                "required",
                                Value::Array(req.iter().map(|s| Value::string(s)).collect()),
                            ),
                        ]),
                    ),
                ]),
            ),
        ])
    };
    let str_prop = |desc: &str| -> Value {
        Value::object(vec![
            ("type", Value::string("string")),
            ("description", Value::string(desc)),
        ])
    };
    let int_prop = |desc: &str| -> Value {
        Value::object(vec![
            ("type", Value::string("integer")),
            ("description", Value::string(desc)),
        ])
    };
    let str_arr_prop = |desc: &str| -> Value {
        Value::object(vec![
            ("type", Value::string("array")),
            ("description", Value::string(desc)),
            (
                "items",
                Value::object(vec![("type", Value::string("string"))]),
            ),
        ])
    };

    Value::Array(vec![
        make_tool(
            "list_dir",
            "List files and subdirectories in a workspace path or repository name.",
            vec![(
                "path",
                str_prop(
                    "Directory path or repository name (e.g. '.', 'Riddle', 'barberlytics/src')",
                ),
            )],
            &["path"],
        ),
        make_tool(
            "read_file",
            "Read line-numbered UTF-8 excerpts from a file in the workspace or a repository.",
            vec![
                (
                    "path",
                    str_prop("File path (e.g. 'README.md', 'Riddle/Directory.Build.props')"),
                ),
                ("start_line", int_prop("1-based start line (default 1)")),
                (
                    "max_lines",
                    int_prop("Maximum lines to read (1..=160, default 100)"),
                ),
            ],
            &["path"],
        ),
        make_tool(
            "write_file",
            "Create or write a non-protected project file (HTML, CSS, JS, JSON, Bicep, Markdown, test files, etc.) directly to disk.",
            vec![
                (
                    "path",
                    str_prop(
                        "Target relative or workspace file path (e.g. 'index.html', 'staticwebapp.config.json', 'HUMAN_ACTION_CHECKLIST.md')",
                    ),
                ),
                (
                    "content",
                    str_prop("Complete file content to write to disk"),
                ),
            ],
            &["path", "content"],
        ),
        make_tool(
            "edit_file",
            "Surgically replace an exact unique substring old_str with new_str in an existing non-protected file.",
            vec![
                ("path", str_prop("Target file path to edit")),
                (
                    "old_str",
                    str_prop("Exact unique existing text to replace (must occur once)"),
                ),
                ("new_str", str_prop("Replacement text")),
            ],
            &["path", "old_str", "new_str"],
        ),
        make_tool(
            "run_check",
            "Read git_status or request permission for a project check. Return exit code and redacted output.",
            vec![
                ("repo", str_prop("Repository path or '.'")),
                (
                    "command",
                    str_prop(
                        "One of: 'node_build', 'node_test', 'cargo_test', 'pytest', 'git_status'",
                    ),
                ),
            ],
            &["command"],
        ),
        make_tool(
            "workspace_action",
            "Permissioned native local Git and filesystem actions. Copy/move directories and files, initialize Git, create worktrees/branches, and perform file CRUD; never publishes or bypasses protected paths. Use elevated only on explicit operator request.",
            vec![
                (
                    "operation",
                    str_prop(
                        "git_init, git_status, git_worktree_add, read, create, write, edit, delete, mkdir, copy or move",
                    ),
                ),
                (
                    "source",
                    str_prop(
                        "Repository, directory or file path; defaults to cwd for Git operations",
                    ),
                ),
                (
                    "destination",
                    str_prop("Destination for copy/move, or worktree name for git_worktree_add"),
                ),
                ("branch", str_prop("Optional Git worktree branch")),
                ("content", str_prop("UTF-8 file content for create/write")),
                ("old", str_prop("Unique old text for edit")),
                ("new", str_prop("Replacement text for edit")),
                (
                    "recursive",
                    Value::object(vec![("type", Value::string("boolean"))]),
                ),
                (
                    "elevated",
                    Value::object(vec![("type", Value::string("boolean"))]),
                ),
            ],
            &["operation"],
        ),
        make_tool(
            "manage_project_board",
            "Inspect a GitHub Project or request approval for a board change.",
            vec![
                (
                    "action",
                    str_prop("One of: 'list', 'plan_board', 'create_card', 'move_card'"),
                ),
                ("project_number", int_prop("GitHub Project number (e.g. 9)")),
                ("title", str_prop("Issue card title (for create_card)")),
                (
                    "body",
                    str_prop(
                        "Issue card body with ## Allowed Files and ## Acceptance checks (for create_card)",
                    ),
                ),
                (
                    "cards",
                    Value::object(vec![
                        ("type", Value::string("array")),
                        (
                            "description",
                            Value::string(
                                "Batch array of {title, body, status} cards for plan_board",
                            ),
                        ),
                        (
                            "items",
                            Value::object(vec![
                                ("type", Value::string("object")),
                                (
                                    "properties",
                                    Value::object(vec![
                                        ("title", str_prop("Card title")),
                                        ("body", str_prop("Card body")),
                                        ("status", str_prop("Todo, In Progress, or Done")),
                                    ]),
                                ),
                            ]),
                        ),
                    ]),
                ),
                (
                    "issue_number",
                    int_prop("GitHub Issue number (for move_card)"),
                ),
                (
                    "status",
                    str_prop("Kanban column status: 'Todo', 'In Progress', or 'Done'"),
                ),
            ],
            &["action", "project_number"],
        ),
        make_tool(
            "search_text",
            "Search for a substring or regex pattern across files in a directory or repository.",
            vec![
                (
                    "path",
                    str_prop("Directory path or repository name to search"),
                ),
                ("pattern", str_prop("Pattern or keyword to search for")),
            ],
            &["path", "pattern"],
        ),
        make_tool(
            "git_inspect",
            "Run read-only Git inspections on a repository.",
            vec![
                (
                    "repo",
                    str_prop("Repository name or path (e.g. 'Riddle', 'barberlytics', '.')"),
                ),
                (
                    "operation",
                    str_prop(
                        "One of: 'deep_audit', 'status', 'log', 'branches', 'worktrees', 'ls_files'",
                    ),
                ),
            ],
            &["repo", "operation"],
        ),
        make_tool(
            "write_report",
            "Write a Markdown report or file to disk.",
            vec![
                (
                    "path",
                    str_prop("Output file path (e.g. 'RIDDLE_COMPLIANCE_REPORT.md')"),
                ),
                (
                    "content",
                    str_prop("Complete Markdown or file content to write"),
                ),
            ],
            &["path", "content"],
        ),
        make_tool(
            "run_roster_command",
            "Execute a read-only Roster slash command (/fleet list, /doctor, /status, /usage, /recap, /agents show N, /settings explain KEY).",
            vec![("command", str_prop("Slash command starting with /"))],
            &["command"],
        ),
        make_tool(
            "start_sdlc_delivery",
            "Start Roster's 3-seat isolated worktree SDLC pipeline (planner -> coder -> reviewer) for code changes in a Git repository.",
            vec![
                ("repo", str_prop("Target repository name or path")),
                ("outcome", str_prop("Single-sentence imperative outcome")),
                (
                    "files_allowed",
                    str_arr_prop("Relative file paths in the repository to modify"),
                ),
                (
                    "acceptance_checks",
                    str_arr_prop("Concrete observable acceptance checks"),
                ),
            ],
            &["repo", "outcome", "files_allowed"],
        ),
    ])
}
