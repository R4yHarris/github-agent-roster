mod agent;
mod ask;
mod banner;
mod board;
mod chat;
mod commands;
mod configuration;
mod delivery;
mod diagnosis;
mod dispatch;
mod elevation;
mod environment;
mod events;
mod history;
mod local_copy;
mod local_tasks;
mod observer;
mod permissions;
mod render;
mod repl;
mod session;
mod sessions;
mod terminal;
#[cfg(test)]
mod tests;
mod translation;
mod tray;
mod workspace;

pub(crate) use banner::installed_revision;
pub(crate) use render::clean_display;

pub use crate::onboard::{
    OnboardConfigOptions, check_app_identity, format_app_identity, render_onboard_config,
    run_onboard,
};
pub use crate::update::run_self_update;
pub use agent::{
    NaturalLanguageTranslation, NlpComplexity, apply_surgical_file_edit,
    canonical_tool_call_signature, check_written_file_syntax, classify_nlp_complexity,
    compact_nlp_messages, estimate_messages_tokens, extract_referenced_project_number,
    extract_requested_deliverable_files, is_protected_agent_edit_path, nlp_agent_tool_definitions,
    parse_natural_language_translation_json,
};
pub use banner::{
    PRODUCT, collect_banner_facts, format_banner, installed_version, record_installed_revision,
    shell_name,
};
pub use board::{
    BoardDeliveryMode, ProjectBoardCard, create_github_project_board, create_project_board_card,
    delete_or_close_github_project_board, format_project_board_view, inspect_repo_pr_compliance,
    list_project_board_cards, open_verified_fork_pull_request, resolve_project_board_linked_repo,
    set_project_card_status,
};
pub use commands::{
    COMMAND_GROUPS, CommandPage, SHELL_EVALUATION_USAGE, ShellEvaluation, canonical_command,
    commands, complete_command, format_help, parse_shell_evaluation_args,
};
pub use configuration::{
    ConfigSetting, ConfigSettingValue, config_setting, private_config_path, public_config,
    set_config_value,
};
pub use delivery::apply_verified_worktree_to_repo;
pub use environment::{find_cargo_executable, find_modern_node_executable, find_node20_executable};
pub use events::EventSink;
pub use history::{ShellHistory, safe_history_line};
pub use local_tasks::run_elevated_workspace;
pub use render::{
    format_context_readout, format_session_status, format_step, strip_vt_only, wrap_narration,
};
pub use repl::{
    is_local_copy_prompt, is_local_workspace_prompt, run_prompt, start_repl, start_repl_with_prompt,
};
pub use session::{ConversationTurn, ShellAction, ShellSession};
pub use terminal::{EditorStep, LineEditor, route_live_run_line};
pub use translation::translate_natural_language_command;
pub use tray::{
    TrayFrame, context_tone, format_context_bar, format_context_percent, format_elapsed,
    format_operator_badges, format_tokens, format_tray, format_tray_context, format_usage,
    queue_lines, render_tray_block,
};
pub use workspace::{
    DriveEntry, RepoEntry, bootstrap_greenfield_repo, deep_inspect_repositories, discover_drives,
    discover_repositories, ensure_repo_git_exclude, is_workspace_inventory_ask,
    match_target_repositories, normalize_and_validate_allowed_files,
    render_markdown_as_html_report, render_targeted_workspace_answer,
    render_workspace_inventory_markdown, resolve_agent_path, resolve_inventory_target_path,
};
