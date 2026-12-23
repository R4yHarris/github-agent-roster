use super::RepoEntry;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub(in crate::shell) fn wants_html_report(text: &str) -> bool {
    static HTML: LazyLock<Result<regex_lite::Regex, regex_lite::Error>> = LazyLock::new(|| {
        regex_lite::Regex::new(r"(?i)\b(?:html\s+report|report\s+in\s+html|nice\s+html|\.html\b)")
    });
    match HTML.as_ref() {
        Ok(pattern) => pattern.is_match(text),
        Err(error) => {
            eprintln!("Invalid HTML report pattern: {error}");
            false
        }
    }
}

pub(in crate::shell) fn in_requested_directory(
    target: PathBuf,
    text: &str,
    matched: &[RepoEntry],
    fallback: &str,
) -> PathBuf {
    let parent = matched.first().and_then(|r| Path::new(&r.path).parent());
    if let Some(directory) = parent.filter(|path| {
        path.file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("repos"))
            && text.to_lowercase().contains("repos directory")
    }) {
        directory.join(
            target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(fallback),
        )
    } else {
        target
    }
}

fn html_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 32);
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn render_inline_md(line: &str) -> String {
    let esc = html_escape(line);
    let mut out = String::new();
    let mut chars = esc.chars().peekable();
    let mut in_code = false;
    let mut in_bold = false;
    while let Some(ch) = chars.next() {
        if ch == '`' {
            if in_code {
                out.push_str("</code>");
                in_code = false;
            } else {
                out.push_str("<code>");
                in_code = true;
            }
            continue;
        }
        if !in_code && ch == '*' && chars.peek() == Some(&'*') {
            let _ = chars.next();
            if in_bold {
                out.push_str("</strong>");
                in_bold = false;
            } else {
                out.push_str("<strong>");
                in_bold = true;
            }
            continue;
        }
        out.push(ch);
    }
    if in_code {
        out.push_str("</code>");
    }
    if in_bold {
        out.push_str("</strong>");
    }
    out
}

fn markdown_to_html_fragment(md: &str) -> String {
    let mut html = String::new();
    let mut in_code_block = false;
    let mut in_list = false;
    let mut in_table = false;
    let mut table_header_done = false;

    for raw_line in md.lines() {
        let trimmed = raw_line.trim_end();
        if trimmed.trim_start().starts_with("```") {
            if in_list {
                html.push_str("</ul>\n");
                in_list = false;
            }
            if in_table {
                html.push_str("</tbody></table></div>\n");
                in_table = false;
                table_header_done = false;
            }
            if in_code_block {
                html.push_str("</code></pre>\n");
                in_code_block = false;
            } else {
                html.push_str("<pre><code>");
                in_code_block = true;
            }
            continue;
        }
        if in_code_block {
            html.push_str(&html_escape(raw_line));
            html.push('\n');
            continue;
        }

        let t = trimmed.trim();
        if t.starts_with('|') && t.ends_with('|') && t.len() > 2 {
            if in_list {
                html.push_str("</ul>\n");
                in_list = false;
            }
            let cells = t[1..t.len() - 1]
                .split('|')
                .map(str::trim)
                .collect::<Vec<_>>();
            let is_sep = cells
                .iter()
                .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')));
            if is_sep {
                continue;
            }
            if !in_table {
                html.push_str("<div class=\"table-wrap\"><table><thead><tr>");
                for cell in &cells {
                    html.push_str(&format!("<th>{}</th>", render_inline_md(cell)));
                }
                html.push_str("</tr></thead><tbody>\n");
                in_table = true;
                table_header_done = true;
            } else if !table_header_done {
                table_header_done = true;
            } else {
                html.push_str("<tr>");
                for cell in &cells {
                    html.push_str(&format!("<td>{}</td>", render_inline_md(cell)));
                }
                html.push_str("</tr>\n");
            }
            continue;
        } else if in_table {
            html.push_str("</tbody></table></div>\n");
            in_table = false;
            table_header_done = false;
        }

        if let Some(item) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
            if !in_list {
                html.push_str("<ul>\n");
                in_list = true;
            }
            html.push_str(&format!("  <li>{}</li>\n", render_inline_md(item)));
            continue;
        } else if in_list {
            html.push_str("</ul>\n");
            in_list = false;
        }

        if t.is_empty() {
            continue;
        }
        if t == "---" || t == "***" {
            html.push_str("<hr/>\n");
            continue;
        }
        if let Some(h4) = t.strip_prefix("#### ") {
            html.push_str(&format!("<h4>{}</h4>\n", render_inline_md(h4)));
        } else if let Some(h3) = t.strip_prefix("### ") {
            html.push_str(&format!("<h3>{}</h3>\n", render_inline_md(h3)));
        } else if let Some(h2) = t.strip_prefix("## ") {
            html.push_str(&format!(
                "<section class=\"card\"><h2>{}</h2>\n",
                render_inline_md(h2)
            ));
        } else if let Some(h1) = t.strip_prefix("# ") {
            html.push_str(&format!("<h1>{}</h1>\n", render_inline_md(h1)));
        } else {
            html.push_str(&format!("<p>{}</p>\n", render_inline_md(t)));
        }
    }
    if in_code_block {
        html.push_str("</code></pre>\n");
    }
    if in_list {
        html.push_str("</ul>\n");
    }
    if in_table {
        html.push_str("</tbody></table></div>\n");
    }
    let open_sections = html.matches("<section class=\"card\">").count();
    let close_sections = html.matches("</section>").count();
    for _ in close_sections..open_sections {
        html.push_str("</section>\n");
    }
    html
}

pub fn render_markdown_as_html_report(
    repo_name: &str,
    markdown_or_html: &str,
    deep_evidence: &str,
) -> String {
    let trimmed = markdown_or_html.trim();
    if trimmed.starts_with("<!DOCTYPE html")
        || trimmed.starts_with("<!doctype html")
        || trimmed.starts_with("<html")
    {
        return trimmed.to_owned();
    }
    let body_html = markdown_to_html_fragment(trimmed);
    let appendix_html = if !deep_evidence.is_empty() && !trimmed.contains("## Appendix:") {
        format!(
            "<section class=\"card\"><h2>Automated Repository Inspection Evidence</h2>\n{}</section>",
            markdown_to_html_fragment(deep_evidence)
        )
    } else {
        String::new()
    };
    let esc_repo = html_escape(repo_name);
    format!(
        "<!DOCTYPE html>\n\
<html lang=\"en\">\n\
<head>\n\
  <meta charset=\"utf-8\" />\n\
  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\" />\n\
  <title>{esc_repo} — Architecture, Quality, Security &amp; Maintainability Report</title>\n\
  <style>\n\
    :root {{ --bg: #0b0f17; --panel: #131b2e; --border: #24324d; --text: #e6edf7; --muted: #9fb0cc; --accent: #38bdf8; --good: #22c55e; --warn: #f59e0b; --code: #090d16; }}\n\
    * {{ box-sizing: border-box; }}\n\
    body {{ margin: 0; font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Inter, Roboto, sans-serif; background: var(--bg); color: var(--text); line-height: 1.62; padding: 2.2rem 1.4rem; }}\n\
    .container {{ max-width: 1180px; margin: 0 auto; }}\n\
    header.hero {{ background: linear-gradient(135deg, #131b2e 0%, #0f172a 100%); border: 1px solid var(--border); border-radius: 14px; padding: 1.8rem 2rem; margin-bottom: 1.6rem; box-shadow: 0 12px 32px rgba(0,0,0,0.35); }}\n\
    header.hero .eyebrow {{ color: var(--accent); font-size: 0.82rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.08em; margin-bottom: 0.4rem; }}\n\
    h1 {{ margin: 0.2rem 0 0.8rem; font-size: 1.85rem; color: #ffffff; }}\n\
    h2 {{ color: var(--accent); font-size: 1.32rem; border-bottom: 1px solid var(--border); padding-bottom: 0.45rem; margin-top: 1.4rem; }}\n\
    h3 {{ color: #f8fafc; font-size: 1.1rem; margin-top: 1.2rem; }}\n\
    h4 {{ color: var(--muted); font-size: 0.96rem; margin-top: 1rem; }}\n\
    section.card {{ background: var(--panel); border: 1px solid var(--border); border-radius: 12px; padding: 1.35rem 1.6rem; margin-bottom: 1.25rem; }}\n\
    p, li {{ color: var(--text); }}\n\
    ul {{ padding-left: 1.35rem; }}\n\
    code {{ background: var(--code); color: #7dd3fc; padding: 0.14rem 0.4rem; border-radius: 5px; font-family: 'Cascadia Code', 'Fira Code', Consolas, monospace; font-size: 0.9em; }}\n\
    pre {{ background: var(--code); border: 1px solid var(--border); border-radius: 8px; padding: 1rem; overflow-x: auto; }}\n\
    pre code {{ padding: 0; background: transparent; color: #e2e8f0; }}\n\
    .table-wrap {{ overflow-x: auto; margin: 1rem 0; }}\n\
    table {{ width: 100%; border-collapse: collapse; background: #0e1525; border: 1px solid var(--border); border-radius: 8px; overflow: hidden; }}\n\
    th, td {{ text-align: left; padding: 0.68rem 0.9rem; border-bottom: 1px solid var(--border); font-size: 0.93rem; vertical-align: top; }}\n\
    th {{ background: #17223b; color: #bae6fd; font-weight: 600; }}\n\
    tr:hover td {{ background: rgba(56, 189, 248, 0.05); }}\n\
    hr {{ border: none; border-top: 1px solid var(--border); margin: 1.6rem 0; }}\n\
    footer {{ text-align: center; color: var(--muted); font-size: 0.85rem; margin-top: 2rem; }}\n\
  </style>\n\
</head>\n\
<body>\n\
  <div class=\"container\">\n\
    <header class=\"hero\">\n\
      <div class=\"eyebrow\">GitHub Agent Roster · Deep Architecture, Quality &amp; Security Audit</div>\n\
      <h1>{esc_repo} — Engineering &amp; Compliance Evaluation Report</h1>\n\
    </header>\n\
    {body_html}\n\
    {appendix_html}\n\
    <footer>Generated by <code>github-agent-roster</code> · Grounded Repository Evidence</footer>\n\
  </div>\n\
</body>\n\
</html>\n"
    )
}
