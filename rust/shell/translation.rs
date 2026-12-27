use crate::Error;
use regex_lite::Regex;
use std::sync::LazyLock;

type Rules = Vec<(Regex, &'static str)>;

fn compile(patterns: &[(&str, &'static str)]) -> Result<Rules, regex_lite::Error> {
    patterns
        .iter()
        .map(|&(pattern, command)| Ok((Regex::new(pattern)?, command)))
        .collect()
}

static FILE_CREATION: LazyLock<Result<Regex, regex_lite::Error>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:make|write|create|generate|save|place|put|update|edit|modify|refactor|fix|implement)\b.*\b(?:file|markdown|\.md\b|\.rs\b|\.mjs\b|\.js\b|\.ts\b|code|readme)\b",
    )
});

static COMMANDS: LazyLock<Result<Rules, regex_lite::Error>> = LazyLock::new(|| {
    compile(&[
        (
            r"(?i)^(?:please\s+|can\s+you\s+|could\s+you\s+)*(?:show|list|display|view|what\s+are|what\s+models\s+are\s+in)\s+(?:me\s+)?(?:my\s+|the\s+|current\s+|configured\s+|available\s+)*fleet(?:\s+(?:models|profiles|list|setup|catalog))?[?.!]*$",
            "/fleet list",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:discover|scan\s+for)\s+(?:local\s+|lan\s+|wsl\s+)*(?:fleet|model|llm)\s+endpoints?[?.!]*$",
            "/fleet discover",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:run\s+)?(?:a\s+|an\s+)?(?:openshell\s+(?:doctor|health\s*check|readiness|check)|check\s+openshell(?:\s+status|\s+readiness)?)[?.!]*$",
            "/doctor openshell",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:run\s+)?(?:a\s+|an\s+)?(?:copilot\s+(?:doctor|health\s*check|readiness|check)|check\s+copilot(?:\s+status|\s+readiness)?)[?.!]*$",
            "/doctor copilot",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:run\s+)?(?:a\s+|an\s+)?(?:doctor|health\s*check|prerequisite\s+check|system\s+check|check\s+prerequisites)[?.!]*$",
            "/doctor",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|check|what\s+is)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+|session\s+|run\s+)*status[?.!]*$",
            "/status",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|view)\s+(?:me\s+)?(?:the\s+|my\s+|active\s+|current\s+)*(?:agents?|processes|workers?)[?.!]*$",
            "/agents",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|view)\s+(?:me\s+)?(?:the\s+|my\s+|active\s+|current\s+)*agent\s+tree[?.!]*$",
            "/agents tree",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|view)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+)*(?:settings|configuration)[?.!]*$",
            "/settings",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|view)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+)*(?:ask\s+)?queue[?.!]*$",
            "/queue list",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|view)\s+(?:me\s+)?(?:the\s+|my\s+|pending\s+)*(?:steering\s+)?notes?[?.!]*$",
            "/steer list",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|check|what\s+is)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+)*(?:token\s+usage|context\s+usage|usage)[?.!]*$",
            "/usage",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|check|what\s+are)\s+(?:me\s+)?(?:the\s+|open\s+|github\s+)*issues[?.!]*$",
            "/issues",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|generate|write|print)\s+(?:me\s+)?(?:the\s+|a\s+)*(?:repo|repository)\s+map[?.!]*$",
            "/map",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|view)\s+(?:me\s+)?(?:the\s+|my\s+|command\s+)*history[?.!]*$",
            "/history",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|view|check)\s+(?:me\s+)?(?:the\s+|my\s+|delivery\s+)*(?:stats|statistics|metrics)[?.!]*$",
            "/stats",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:check\s+for\s+(?:roster\s+)?updates?|is\s+roster\s+up\s+to\s+date)[?.!]*$",
            "/update --check",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:update|upgrade)\s+roster[?.!]*$",
            "/update",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:compact|compress)\s+(?:the\s+|my\s+)?(?:context|history|conversation)(?:\s+aggressively)?[?.!]*$",
            "/compact",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|check|what\s+is)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+)*(?:fleet\s+)?(?:routing|route|auto-route)(?:\s+status)?[?.!]*$",
            "/route status",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|view)\s+(?:me\s+)?(?:the\s+|my\s+)*(?:github\s+)?(?:project\s+|kanban\s+)?boards?[?.!]*$",
            "/board",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|check|what\s+is)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+)*(?:auth|authentication|credentials?|login)(?:\s+status|\s+scopes?)?[?.!]*$",
            "/auth status",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|check|what\s+are)\s+(?:me\s+)?(?:the\s+|my\s+|current\s+)*(?:permissions?|permission\s+gate|approvals?)(?:\s+status|\s+mode)?[?.!]*$",
            "/permissions status",
        ),
    ])
});

static WITH_ARGUMENT: LazyLock<Result<Rules, regex_lite::Error>> = LazyLock::new(|| {
    compile(&[
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:reset)\s+(?:the\s+|my\s+)?(?:github\s+)?(?:project|kanban|board)(?:\s+board)?\s+#?(\d+)[?.!]*$",
            "/board reset",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:run|execute)\s+(?:the\s+|my\s+)?(?:github\s+)?(?:project|kanban|board)(?:\s+board)?\s+#?(\d+)[?.!]*$",
            "/board run",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:delete|remove)\s+(?:the\s+|my\s+)?(?:github\s+)?(?:project|kanban|board)(?:\s+board)?\s+#?(\d+)[?.!]*$",
            "/board delete",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:close)\s+(?:the\s+|my\s+)?(?:github\s+)?(?:project|kanban|board)(?:\s+board)?\s+#?(\d+)[?.!]*$",
            "/board close",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:show|list|view|inspect)\s+(?:the\s+|my\s+)?(?:github\s+)?(?:project|kanban|board)(?:\s+board)?\s+#?(\d+)[?.!]*$",
            "/board list",
        ),
        (
            r"(?i)^(?:please\s+)?(?:switch\s+to|use|select)\s+(?:fleet\s+|profile\s+|model\s+)?([a-z0-9][a-z0-9._-]{1,63})[?.!]*$",
            "/fleet use",
        ),
        (
            r"(?i)^(?:please\s+|can\s+you\s+)*(?:search|find\s+in)\s+(?:my\s+|the\s+)?history(?:\s+for)?\s+(.+?)[?.!]*$",
            "/history search",
        ),
    ])
});

pub(super) fn recognize(text: &str) -> Result<Option<String>, Error> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains('\n') {
        return Ok(None);
    }
    let invalid =
        |e: &regex_lite::Error| Error::new("Error", format!("Invalid shell command pattern: {e}"));
    if FILE_CREATION.as_ref().map_err(invalid)?.is_match(trimmed) {
        return Ok(None);
    }
    for (pattern, command) in COMMANDS.as_ref().map_err(invalid)? {
        if pattern.is_match(trimmed) {
            return Ok(Some((*command).to_owned()));
        }
    }
    for (pattern, command) in WITH_ARGUMENT.as_ref().map_err(invalid)? {
        if let Some(arg) = pattern.captures(trimmed).and_then(|caps| caps.get(1)) {
            let value = arg.as_str();
            if *command == "/fleet use"
                && ["it", "this", "that", "them"]
                    .iter()
                    .any(|word| word.eq_ignore_ascii_case(value))
            {
                return Ok(None);
            }
            return Ok(Some(format!("{command} {value}")));
        }
    }
    Ok(None)
}

pub fn translate_natural_language_command(text: &str) -> Option<String> {
    match recognize(text) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("{}", error.message);
            None
        }
    }
}
