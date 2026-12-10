use super::*;

/// Secondary text: readable on the palette background (second-brain's "muted").
pub(super) fn dim() -> Style {
    Style::default().fg(th::muted())
}

pub(super) fn bold() -> Style {
    Style::default().fg(th::text()).add_modifier(Modifier::BOLD)
}

/// Base style of everything miso draws: palette text on palette background.
pub(super) fn base() -> Style {
    Style::default().fg(th::text()).bg(th::bg())
}

pub(super) fn kv(k: &str, v: &str) -> Line<'static> {
    Line::from(vec![Span::styled(format!("  {k:<12} "), dim()), Span::raw(v.to_string())])
}

pub(super) fn secs(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 60 {
        format!("{} min {:02} s", s / 60, s % 60)
    } else {
        format!("{s} s")
    }
}

pub(super) fn tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

/// Name of a permissions level in the status line and Shift-Tab (as in Claude Code's modes).
pub(super) fn mode_label(level: &str) -> &'static str {
    match level {
        "read" => "plan (read-only)",
        "auto" => "auto",
        "all" => "all (no sandbox)",
        _ => "edits",
    }
}

pub(super) fn permissions_text(level: &str) -> &'static str {
    match level {
        "read" => "read — read-only (codex read-only, agy plan); claude per your settings",
        "auto" => "auto — the agents' automatic approval modes (sandbox kept)",
        "all" => "all — no sandbox, nothing asked: agents read, write and run anything as you (Shift-Tab to change)",
        _ => "edits — project files may be edited; anything else needing approval is denied (shown as ✗)",
    }
}

pub(super) fn wrap_line(s: &str, w: usize, style: Style) -> Vec<Line<'static>> {
    markdown::wrap_toks(&[(s.to_string(), style)], w, w)
        .into_iter()
        .map(|toks| Line::from(toks.into_iter().map(|(t, st)| Span::styled(t, st)).collect::<Vec<_>>()))
        .collect()
}

pub(super) fn prefixed(text: &str, first: &str, w: usize, style: Style) -> Vec<Line<'static>> {
    let pw = first.width();
    markdown::wrap_toks(&[(text.to_string(), style)], w.saturating_sub(pw).max(8), w.saturating_sub(pw).max(8))
        .into_iter()
        .enumerate()
        .map(|(i, toks)| {
            let p = if i == 0 { first.to_string() } else { " ".repeat(pw) };
            let mut spans = vec![Span::styled(p, style)];
            spans.extend(toks.into_iter().map(|(t, s)| Span::styled(t, s)));
            Line::from(spans)
        })
        .collect()
}

/// The user's message, on a panel-coloured band across the whole width.
pub(super) fn render_user(user: &str, w: usize) -> Vec<Line<'static>> {
    let band = Style::default().bg(th::panel());
    let st = band.fg(th::text()).add_modifier(Modifier::BOLD);
    let mut out = vec![Line::raw("")];
    for (i, l) in user.split('\n').enumerate() {
        for (j, toks) in markdown::wrap_toks(&[(l.to_string(), st)], w.saturating_sub(4), w.saturating_sub(4)).into_iter().enumerate() {
            let p = if i == 0 && j == 0 {
                Span::styled(" › ", band.fg(th::accent()).add_modifier(Modifier::BOLD))
            } else {
                Span::styled("   ", band)
            };
            let used: usize = 3 + toks.iter().map(|(t, _)| t.width()).sum::<usize>();
            let mut spans = vec![p];
            spans.extend(toks.into_iter().map(|(t, s)| Span::styled(t, s)));
            spans.push(Span::styled(" ".repeat(w.saturating_sub(used)), band));
            out.push(Line::from(spans));
        }
    }
    out
}

pub(super) fn source_short(s: &Source) -> &'static str {
    match s {
        Source::Fallback(_) => "reference",
        Source::Manual => "manual",
        Source::SingleCandidate => "single candidate",
        Source::Llm => "selector",
        Source::Continue => "continued",
        Source::Rule => "rule",
        Source::Quota => "quota",
    }
}

pub(super) fn render_head(r: &Reply, w: usize) -> Vec<Line<'static>> {
    let Some(d) = &r.decision else { return vec![] };
    let c = th::agent(&d.profile.agent.to_string());
    let mut head = vec![
        Span::styled("● ", Style::default().fg(c)),
        Span::styled(d.profile.id.clone(), Style::default().fg(c).add_modifier(Modifier::BOLD)),
        Span::styled(format!("  {}", d.profile.label()), dim()),
        Span::styled(format!(" · {}", source_short(&d.source)), dim()),
    ];
    if r.handed > 0 {
        head.push(Span::styled(format!(" · context handed over: {}", r.handed), Style::default().fg(th::tone())));
    }
    let mut out = vec![Line::raw(""), Line::from(head)];
    if !d.reason.is_empty() {
        // one line: the whole reason is in /why
        let first = d.reason.lines().next().unwrap_or("");
        out.push(Line::styled(format!("  {}", truncate_w(first, w.saturating_sub(3))), dim().add_modifier(Modifier::ITALIC)));
    }
    out
}

/// Files put back by /undo or /redo (A: created since the snapshot, so removed).
pub(super) fn files_lines(files: &[(char, String)]) -> Vec<Line<'static>> {
    let mut out = vec![];
    for (st, p) in files.iter().take(30) {
        let what = match st {
            'A' => "removed",
            'D' => "restored",
            _ => "reverted",
        };
        out.push(Line::styled(format!("    {what:<9}{p}"), dim()));
    }
    if files.len() > 30 {
        out.push(Line::styled(format!("    … {} more", files.len() - 30), dim()));
    }
    out
}

/// A user message for `claude --input-format stream-json`: the text and the images (base64).
pub(super) fn claude_message(text: &str, images: &[PathBuf]) -> String {
    let mut content = vec![serde_json::json!({"type": "text", "text": text})];
    for p in images {
        if let Ok(bytes) = std::fs::read(p) {
            content.push(serde_json::json!({"type": "image", "source": {"type": "base64", "media_type": extras::media_type(p), "data": base64(&bytes)}}));
        }
    }
    format!("{}\n", serde_json::json!({"type": "user", "message": {"role": "user", "content": content}}))
}

pub(super) fn render_part(p: &Part, w: usize, root: &str) -> Vec<Line<'static>> {
    match p {
        Part::Text(t) => {
            let mut v = vec![Line::raw("")];
            v.extend(markdown::render(t, w, "  ", root));
            v
        }
        Part::Tool(t) => render_tool(t, w, None),
        Part::Warn(t) => prefixed(t, "  ! ", w, Style::default().fg(th::warn())),
        Part::Blocked(t) => prefixed(t, "  ✗ ", w, Style::default().fg(th::warn())),
        Part::Steer(t) => {
            let mut v = vec![Line::raw("")];
            v.extend(prefixed(t, "  › ", w, Style::default().fg(th::text()).add_modifier(Modifier::BOLD)));
            v.push(Line::styled("    (sent while the agent was working)", dim()));
            v
        }
    }
}

/// The plan as a checklist: ✔ done, ◐ in progress, □ to do.
pub(super) fn render_plan(plan: &[(String, String)], w: usize) -> Vec<Line<'static>> {
    let done = plan.iter().filter(|(s, _)| s == "completed").count();
    let mut out =
        vec![Line::raw(""), Line::from(vec![Span::styled("  • Plan", bold()), Span::styled(format!("  {done}/{}", plan.len()), dim())])];
    for (st, step) in plan {
        let (mark, style) = match st.as_str() {
            "completed" => ("✔", Style::default().fg(th::muted()).add_modifier(Modifier::CROSSED_OUT)),
            "in_progress" => ("◐", Style::default().fg(th::text()).add_modifier(Modifier::BOLD)),
            _ => ("□", Style::default().fg(th::text())),
        };
        out.extend(prefixed(step, &format!("    {mark} "), w, style));
    }
    out
}

pub(super) fn approval_verb(tool: &str) -> String {
    match tool {
        "Bash" => "run a command".into(),
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => "edit a file".into(),
        "WebFetch" => "fetch a page".into(),
        "WebSearch" => "search the web".into(),
        t => format!("use {t}"),
    }
}

/// Body of the approval panel: what would run, then the options.
pub(super) fn approval_lines(r: &approve::Request, options: &[String], sel: usize, w: usize, more: usize) -> Vec<Line<'static>> {
    let i = &r.input;
    let what = ["command", "file_path", "notebook_path", "url", "query", "pattern", "path"]
        .iter()
        .find_map(|k| i[*k].as_str().map(String::from))
        .unwrap_or_else(|| i.to_string());
    let mut out = vec![];
    let mut head = vec![Span::styled(format!(" {}", r.tool), Style::default().fg(th::text()).add_modifier(Modifier::BOLD))];
    if let Some(d) = i["description"].as_str() {
        head.push(Span::styled(format!("  {}", truncate_w(d, w.saturating_sub(r.tool.width() + 4))), dim()));
    }
    out.push(Line::from(head));
    let body = markdown::wrap_toks(&[(what, Style::default().fg(th::tone()))], w.saturating_sub(3).max(8), w.saturating_sub(3).max(8));
    let n = body.len();
    for (k, toks) in body.into_iter().take(3).enumerate() {
        let mut spans = vec![Span::raw("   ")];
        spans.extend(toks.into_iter().map(|(t, s)| Span::styled(t, s)));
        if k == 2 && n > 3 {
            spans.push(Span::styled(" …", dim()));
        }
        out.push(Line::from(spans));
    }
    for (k, o) in options.iter().enumerate() {
        let (mark, st) = if k == sel {
            ("›", Style::default().fg(th::accent()).add_modifier(Modifier::BOLD))
        } else {
            (" ", Style::default().fg(th::text()))
        };
        out.push(Line::from(vec![Span::styled(format!(" {mark} {}. ", k + 1), st), Span::styled(truncate_w(o, w.saturating_sub(6)), st)]));
    }
    let more = if more > 0 { format!(" · {more} more waiting") } else { String::new() };
    out.push(Line::styled(format!(" ↑↓ choose · Enter confirm · 1 2 3 · Esc no{more}"), dim()));
    out
}

/// Remove terminal escape sequences (colours, cursor moves) from a command's output.
pub(super) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            match it.peek() {
                Some('[') => {
                    it.next();
                    for d in it.by_ref() {
                        if ('@'..='~').contains(&d) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    for d in it.by_ref() {
                        if d == '\x07' {
                            break;
                        }
                    }
                }
                _ => {
                    it.next();
                }
            }
        } else if c == '\r' || (c.is_control() && c != '\n' && c != '\t') {
            continue;
        } else {
            out.push(c);
        }
    }
    out
}

/// A tool call, Codex style: `• Bash ls -la` (green when it worked, red when it failed, a
/// spinner while it runs), then `└` and the first lines of its output or error.
/// Reads, searches and commands are summed up per group (as in Claude Code); edits keep
/// their diff.
pub(super) fn quiet(t: &Tool) -> bool {
    t.diff.is_empty() && !matches!(t.name(), "Edit" | "MultiEdit" | "Write" | "NotebookEdit" | "write_to_file" | "replace_file_content")
}

/// End of the segment starting at `i`: a run of quiet tools (compact mode), or one part.
pub(super) fn segment_end(parts: &[Part], i: usize, full: bool) -> usize {
    let is_q = |p: &Part| matches!(p, Part::Tool(t) if quiet(t));
    if full || !is_q(&parts[i]) {
        return i + 1;
    }
    let mut j = i + 1;
    while j < parts.len() && is_q(&parts[j]) {
        j += 1;
    }
    j
}

/// End of the part of a text being streamed that will not change any more: up to its last
/// blank line outside a code block, once the next paragraph has started and is not a list item,
/// an indented or quoted line or a table row (they could still belong to the block above).
pub(super) fn stable_prefix(t: &str) -> usize {
    let mut fence = false;
    let mut best = 0;
    let mut pos = 0;
    let mut prev_blank = false;
    let mut blank_at = None;
    for line in t.split_inclusive('\n') {
        let complete = line.ends_with('\n');
        let l = line.trim_end();
        let lt = l.trim_start();
        if !fence && !l.is_empty() && prev_blank {
            if let Some(at) = blank_at {
                let listy = lt.starts_with(['-', '*', '+', '>', '|'])
                    || lt.split_once(['.', ')']).is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
                if !line.starts_with([' ', '\t']) && !listy {
                    best = at;
                }
            }
        }
        if (lt.starts_with("```") || lt.starts_with("~~~")) && complete {
            fence = !fence;
        }
        let blank = l.is_empty() && complete;
        if blank && !prev_blank && !fence && pos > 0 {
            blank_at = Some(pos);
        }
        prev_blank = blank;
        pos += line.len();
    }
    best
}

pub(super) fn render_segment(seg: &[Part], w: usize, root: &str, full: bool, spin: Option<&str>) -> Vec<Line<'static>> {
    match seg {
        [Part::Tool(t)] if full || !quiet(t) => render_tool(t, w, spin),
        [p] if !matches!(p, Part::Tool(_)) => render_part(p, w, root),
        _ => {
            let tools: Vec<&Tool> = seg.iter().filter_map(|p| if let Part::Tool(t) = p { Some(t) } else { None }).collect();
            tool_group(&tools, w, spin)
        }
    }
}

/// What a tool does, for the group summary: (verb, one, many).
pub(super) fn tool_family(name: &str) -> (&'static str, &'static str, &'static str) {
    match name {
        "Bash" | "Shell" | "BashOutput" | "KillShell" | "run_command" | "exec_command" | "command_status" => {
            ("ran", "shell command", "shell commands")
        }
        "Read" | "NotebookRead" | "read_file" | "view_file" | "view_code_item" | "view_file_outline" => ("read", "file", "files"),
        "Grep" | "Glob" | "grep_search" | "find_by_name" | "codebase_search" | "ToolSearch" => ("searched for", "pattern", "patterns"),
        "LS" | "list_dir" | "list_directory" => ("listed", "directory", "directories"),
        "WebFetch" | "read_url_content" => ("fetched", "page", "pages"),
        "WebSearch" | "Search" | "search_web" => ("ran", "web search", "web searches"),
        "Task" | "Agent" => ("ran", "agent", "agents"),
        "TodoWrite" | "update_plan" => ("updated", "the plan", "the plan"),
        "MCP" => ("called", "MCP tool", "MCP tools"),
        _ => ("used", "tool", "tools"),
    }
}

/// "Ran 3 shell commands, read 2 files · 1 failed", and under it, while it runs, the action
/// in progress.
pub(super) fn group_summary(tools: &[&Tool]) -> String {
    let mut fams: Vec<((&str, &str, &str), usize)> = vec![];
    for t in tools {
        let f = tool_family(t.name());
        match fams.iter_mut().find(|(g, _)| *g == f) {
            Some((_, n)) => *n += 1,
            None => fams.push((f, 1)),
        }
    }
    let parts: Vec<String> = fams
        .iter()
        .enumerate()
        .map(|(i, ((verb, one, many), n))| {
            let verb = if i == 0 {
                let mut c = verb.chars();
                c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
            } else {
                verb.to_string()
            };
            if one.starts_with("the ") {
                format!("{verb} {one}")
            } else {
                format!("{verb} {n} {}", if *n == 1 { one } else { many })
            }
        })
        .collect();
    parts.join(", ")
}

pub(super) fn tool_group(tools: &[&Tool], w: usize, spin: Option<&str>) -> Vec<Line<'static>> {
    let failed = tools.iter().filter(|t| matches!(t.result, Some((false, _)))).count();
    let running = tools.iter().copied().find(|t| t.pending());
    let bullet = match (running, spin) {
        (Some(_), Some(s)) => Span::styled(format!("  {s} "), Style::default().fg(th::tone())),
        _ if failed > 0 => Span::styled("  • ", Style::default().fg(th::due())),
        _ if tools.iter().all(|t| t.result.is_some()) => Span::styled("  • ", Style::default().fg(th::ok())),
        _ => Span::styled("  • ", Style::default().fg(th::faint())),
    };
    let text = group_summary(tools);
    let mut head = vec![bullet, Span::styled(text.clone(), Style::default().fg(th::text()).add_modifier(Modifier::BOLD))];
    let mut used = 4 + text.width();
    if failed > 0 {
        let f = format!(" · {failed} failed");
        used += f.width();
        head.push(Span::styled(f, Style::default().fg(th::due())));
    }
    // one call: what it was about (the file, the command)
    if let [t] = tools {
        if spin.is_none() {
            let arg = t.title.split_once(' ').map(|x| x.1).unwrap_or("");
            if !arg.is_empty() && w > used + 8 {
                head.push(Span::styled(format!(" · {}", truncate_w(arg, w - used - 3)), dim()));
            }
        }
    }
    let mut out = vec![Line::from(head)];
    // while it runs: the call in progress, as in Claude Code
    if spin.is_some() {
        if let Some(t) = running.or(tools.last().copied()) {
            out.push(Line::from(vec![Span::styled("    └ ", dim()), Span::styled(truncate_w(&t.title, w.saturating_sub(7)), dim())]));
        }
    }
    out
}

pub(super) fn render_tool(t: &Tool, w: usize, spin: Option<&str>) -> Vec<Line<'static>> {
    let (name, arg) = t.title.split_once(' ').unwrap_or((t.title.as_str(), ""));
    let bullet = match (&t.result, spin) {
        (None, Some(s)) => Span::styled(format!("  {s} "), Style::default().fg(th::tone())),
        (Some((true, _)), _) => Span::styled("  • ", Style::default().fg(th::ok())),
        (Some((false, _)), _) => Span::styled("  • ", Style::default().fg(th::due())),
        (None, None) => Span::styled("  • ", Style::default().fg(th::faint())),
    };
    let head = vec![bullet, Span::styled(name.to_string(), Style::default().fg(th::text()).add_modifier(Modifier::BOLD))];
    let used = 4 + name.width() + 1;
    let mut out = vec![];
    let arg_lines = markdown::wrap_toks(
        &[(arg.to_string(), Style::default().fg(th::muted()))],
        w.saturating_sub(used).max(8),
        w.saturating_sub(6).max(8),
    );
    for (i, toks) in arg_lines.into_iter().enumerate() {
        let mut spans = if i == 0 {
            let mut h = head.clone();
            h.push(Span::raw(" "));
            h
        } else {
            vec![Span::raw("      ")]
        };
        spans.extend(toks.into_iter().map(|(t, s)| Span::styled(t, s)));
        out.push(Line::from(spans));
    }
    if out.is_empty() {
        out.push(Line::from(head));
    }
    let Some((ok, output)) = &t.result else { return out };
    if *ok && !t.diff.is_empty() {
        let (add, del) = diff::counts(&t.diff);
        if let Some(first) = out.first_mut() {
            first.spans.push(Span::styled(format!("  +{add}"), Style::default().fg(th::ok())));
            first.spans.push(Span::styled(format!(" −{del}"), Style::default().fg(th::due())));
        }
        out.extend(render_diff(&t.diff, w, 16));
        return out;
    }
    let clean = if !*ok && output.contains("doesn't want to proceed") { "declined by you".to_string() } else { strip_ansi(output) };
    let lines: Vec<&str> = clean.lines().map(|l| l.trim_end()).filter(|l| !l.trim().is_empty()).collect();
    if lines.is_empty() {
        return out;
    }
    let shell = matches!(name, "Bash" | "Shell" | "run_command" | "BashOutput");
    let style = if *ok { dim() } else { Style::default().fg(th::due()) };
    let shown: Vec<String> = if *ok && !shell {
        // reads, edits, searches: one line is enough
        if lines.len() > 1 {
            vec![format!("{} lines", lines.len())]
        } else {
            vec![lines[0].to_string()]
        }
    } else {
        let max = 4;
        let mut v: Vec<String> = lines.iter().take(max).map(|l| l.to_string()).collect();
        if lines.len() > max {
            v.push(format!("… +{} lines", lines.len() - max));
        }
        v
    };
    for (i, l) in shown.iter().enumerate() {
        let prefix = if i == 0 { "    └ " } else { "      " };
        out.push(Line::from(vec![Span::styled(prefix, dim()), Span::styled(truncate_w(l, w.saturating_sub(7)), style)]));
    }
    out
}

/// Diff lines under an edit: line number, sign, text (green added, red removed, dim context).
pub(super) fn render_diff(d: &[diff::DiffLine], w: usize, max: usize) -> Vec<Line<'static>> {
    let mut out = vec![];
    for (i, l) in d.iter().take(max).enumerate() {
        let prefix = if i == 0 { "    └ " } else { "      " };
        if l.kind == '⋮' {
            out.push(Line::from(vec![Span::styled(prefix, dim()), Span::styled("   ⋮", dim())]));
            continue;
        }
        let (sign_st, text_st) = match l.kind {
            '+' => (Style::default().fg(th::ok()).add_modifier(Modifier::BOLD), Style::default().fg(th::ok())),
            '-' => (Style::default().fg(th::due()).add_modifier(Modifier::BOLD), Style::default().fg(th::due())),
            _ => (dim(), dim()),
        };
        let num = l.line.map(|n| format!("{n:>4} ")).unwrap_or_else(|| "     ".into());
        let text = l.text.replace('\t', "    ");
        out.push(Line::from(vec![
            Span::styled(prefix, dim()),
            Span::styled(num, Style::default().fg(th::faint())),
            Span::styled(format!("{} ", l.kind), sign_st),
            Span::styled(truncate_w(&text, w.saturating_sub(14)), text_st),
        ]));
    }
    if d.len() > max {
        out.push(Line::styled(format!("      … +{} lines", d.len() - max), dim()));
    }
    out
}

pub(super) fn render_foot(r: &Reply, w: usize) -> Vec<Line<'static>> {
    let mut out = vec![];
    let el = r.elapsed.map(secs).unwrap_or_default();
    let tok = match (r.usage.input_tokens, r.usage.output_tokens) {
        (None, None) => String::new(),
        (i, o) => format!(" · {} ↑ {} ↓", i.map(tokens).unwrap_or("?".into()), o.map(tokens).unwrap_or("?".into())),
    };
    let model = r.model.as_deref().map(|m| format!(" · {m}")).unwrap_or_default();
    let warn = Style::default().fg(th::warn());
    if !r.plan.is_empty() {
        out.extend(render_plan(&r.plan, w));
    }
    match r.state {
        State::Done => {
            if !r.parts.iter().any(|p| matches!(p, Part::Text(t) if !t.trim().is_empty())) {
                out.push(Line::raw(""));
                out.push(Line::styled("  ! the agent stopped without replying", warn));
                for l in &r.stderr {
                    out.extend(prefixed(l, "    ", w, dim()));
                }
            }
            out.push(Line::raw(""));
            out.push(Line::from(vec![
                Span::styled("  ✓ ", Style::default().fg(th::ok())),
                Span::styled(format!("{el}{model}{tok}"), dim()),
            ]));
            if r.parts.iter().any(|p| matches!(p, Part::Blocked(_))) {
                out.extend(prefixed(
                    "some actions were denied for lack of approval: /native (Ctrl-O) to grant them in the native TUI, or /permissions",
                    "  ↳ ",
                    w,
                    warn,
                ));
            }
        }
        State::Failed => {
            out.push(Line::raw(""));
            out.extend(prefixed(r.error.as_deref().unwrap_or("failed"), "  ✗ ", w, Style::default().fg(th::due())));
        }
        State::Interrupted => {
            out.push(Line::raw(""));
            out.push(Line::styled(format!("  ■ {} · {el}", r.error.as_deref().unwrap_or("interrupted")), warn));
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_prefix_stops_at_finished_paragraphs() {
        assert_eq!(stable_prefix("Hello world"), 0);
        assert_eq!(stable_prefix("One.\n\nTwo"), 5);
        assert_eq!(stable_prefix("One.\n\n"), 0, "next paragraph not started");
        assert_eq!(stable_prefix("- a\n\n- b"), 0, "a list may go on");
        assert_eq!(stable_prefix("```\ncode\n\nmore"), 0, "inside a code block");
        assert_eq!(stable_prefix("```\ncode\n```\n\nAfter"), 13);
        assert_eq!(stable_prefix("A\n\nB\n\nC"), 5);
    }

    #[test]
    fn streamed_paragraphs_render_like_the_whole_text() {
        let full = "# Title\n\nSome **bold** text that is long enough to wrap around the narrow width used here.\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n```rust\nfn x() {}\n\nfn y() {}\n```\n\n- one\n- two\n\n1. first\n2. second\n\n> quoted\n\nThe end.";
        let text = |ls: Vec<Line>| ls.iter().map(|l| l.spans.iter().map(|s| s.content.to_string()).collect::<String>()).collect::<Vec<_>>();
        let whole = text(markdown::render(full, 40, "  ", "/"));
        for k in 1..=full.len() {
            if !full.is_char_boundary(k) {
                continue;
            }
            let b = stable_prefix(&full[..k]);
            if b > 0 {
                let part = text(markdown::render(&full[..b], 40, "  ", "/"));
                assert_eq!(part[..], whole[..part.len()], "cut at {b}");
            }
        }
    }

    #[test]
    fn tools_are_summed_up_per_group() {
        let t = |title: &str, ok: Option<bool>| Tool {
            id: Some("x".into()),
            title: title.into(),
            result: ok.map(|o| (o, String::new())),
            input: serde_json::Value::Null,
            diff: vec![],
        };
        let parts = vec![
            Part::Tool(t("Bash ls src", Some(true))),
            Part::Tool(t("Bash cat nope", Some(false))),
            Part::Tool(t("Read Cargo.toml", Some(true))),
            Part::Tool(t("Grep fn main", Some(true))),
            Part::Tool(t("Edit src/a.rs", Some(true))),
            Part::Text("done".into()),
        ];
        assert_eq!(segment_end(&parts, 0, false), 4);
        assert_eq!(segment_end(&parts, 4, false), 5);
        assert_eq!(segment_end(&parts, 0, true), 1);
        let tools: Vec<&Tool> = parts[..4].iter().filter_map(|p| if let Part::Tool(t) = p { Some(t) } else { None }).collect();
        assert_eq!(group_summary(&tools), "Ran 2 shell commands, read 1 file, searched for 1 pattern");
        let text: String = tool_group(&tools, 100, None)[0].spans.iter().map(|s| s.content.to_string()).collect();
        assert!(text.ends_with("· 1 failed"), "{text}");
        assert_eq!(group_summary(&[&t("TodoWrite x", None), &t("TodoWrite y", None)]), "Updated the plan");
    }
}
