use super::*;

/// `/usage`: one block per agent, one gauge per quota window (part LEFT, coloured by how
/// much is left), reset time, the profiles that draw on it and whether routing still uses them.
pub(super) fn usage_lines(cfg: &Config, qs: &[crate::quotas::AgentQuota], w: usize) -> Vec<Line<'static>> {
    let threshold = cfg.min_remaining_pct / 100.0;
    let level = |left: f64| {
        if left < threshold.max(0.10) {
            th::due()
        } else if left < 0.5 {
            th::warn()
        } else {
            th::ok()
        }
    };
    let mut l = vec![Line::from(vec![
        Span::styled("  Quota left", bold()),
        Span::styled(format!("  · routing skips a profile under {} % in any window", cfg.min_remaining_pct), dim()),
    ])];
    for kind in [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity] {
        let profiles: Vec<&Profile> = cfg.profiles.iter().filter(|p| p.enabled && p.agent == kind).collect();
        let q = qs.iter().find(|q| q.agent == kind.to_string());
        if profiles.is_empty() && q.is_none() {
            continue;
        }
        let name = agents_text(&[kind]);
        l.push(Line::raw(""));
        let mut head =
            vec![Span::styled(format!("  {name}"), Style::default().fg(th::agent(&kind.to_string())).add_modifier(Modifier::BOLD))];
        if let Some(q) = q {
            use crate::quotas::Extra;
            for e in &q.extra {
                match e {
                    Extra::Plan(p) => head.push(Span::styled(format!("  {p} plan"), dim())),
                    Extra::LimitReached(_) => {
                        head.push(Span::styled("  · limit reached", Style::default().fg(th::due()).add_modifier(Modifier::BOLD)))
                    }
                    Extra::ResetCredits(n) => head.push(Span::styled(
                        format!("  · {n} full reset credit{} available", if *n > 1 { "s" } else { "" }),
                        Style::default().fg(th::tone()),
                    )),
                    Extra::Credits(c) => head.push(Span::styled(format!("  · credits {c}"), dim())),
                    _ => {}
                }
            }
            if q.source == crate::quotas::SourceKind::CodexJournal && q.observed_at > 0 {
                head.push(Span::styled(
                    format!("  · from its journal, {} (live query failed)", store::ago(q.observed_at)),
                    Style::default().fg(th::warn()),
                ));
            }
        }
        l.push(Line::from(head));
        let Some(q) = q else {
            l.push(Line::styled("    not queried (executable missing)", dim()));
            continue;
        };
        let gauges = crate::limits::gauges(q);
        if gauges.is_empty() {
            let why = q.error.clone().unwrap_or_else(|| "no quota reported yet".into());
            l.extend(prefixed(&format!("unavailable — {why}"), "    ", w, Style::default().fg(th::warn())));
        }
        let label = |g: &crate::limits::Gauge| if g.group.is_empty() { g.window.clone() } else { format!("{} {}", g.group, g.window) };
        let lw = gauges.iter().map(|g| label(g).width()).max().unwrap_or(4).max(4);
        let bw = w.saturating_sub(4 + lw + 2 + 7 + 22).clamp(10, 32);
        // agy: each model group has its own windows and profiles; other agents share theirs
        let per_group = kind == AgentKind::Antigravity;
        let in_group = |p: &Profile, group: &str| {
            let m = p.model.as_deref().unwrap_or("").to_lowercase();
            if group == "Gemini" {
                m.contains("gemini") || m.is_empty()
            } else {
                !m.contains("gemini") && !m.is_empty()
            }
        };
        let mut groups: Vec<String> = vec![];
        for g in &gauges {
            if !groups.contains(&g.group) {
                groups.push(g.group.clone());
            }
        }
        let mut listed: Vec<&str> = vec![];
        for (gi, group) in groups.iter().enumerate() {
            for g in gauges.iter().filter(|g| &g.group == group) {
                let full = ((g.left * bw as f64).round() as usize).min(bw);
                let c = level(g.left);
                l.push(Line::from(vec![
                    Span::styled(format!("    {:<lw$}  ", label(g)), Style::default().fg(th::text())),
                    Span::styled("█".repeat(full), Style::default().fg(c)),
                    Span::styled("░".repeat(bw - full), Style::default().fg(th::faint())),
                    Span::styled(format!(" {:>4.0}%", g.left * 100.0), Style::default().fg(c).add_modifier(Modifier::BOLD)),
                    Span::styled(if g.reset.is_empty() { String::new() } else { format!("  resets {}", g.reset) }, dim()),
                ]));
            }
            let last = gi + 1 == groups.len();
            if !per_group && !last {
                continue;
            }
            let mine: Vec<&&Profile> =
                profiles.iter().filter(|p| !listed.contains(&p.id.as_str()) && (!per_group || in_group(p, group))).collect();
            listed.extend(mine.iter().map(|p| p.id.as_str()));
            l.extend(profile_lines(&mine, qs, threshold, w));
        }
        if gauges.is_empty() {
            l.extend(profile_lines(&profiles.iter().collect::<Vec<_>>(), qs, threshold, w));
        }
    }
    l
}

/// `/skills`: one aligned row per skill — name, which agents have it, description.
pub(super) fn skills_lines(skills: &[Skill], w: usize) -> Vec<Line<'static>> {
    let mut l = vec![Line::from(vec![
        Span::styled("  Skills", bold()),
        Span::styled(format!("  · {} found · $name or /name uses one; routing goes to an agent that has it", skills.len()), dim()),
    ])];
    l.push(Line::raw(""));
    let nw = skills.iter().map(|s| s.name.width() + 1).max().unwrap_or(8).min(26);
    for s in skills {
        let mut spans = vec![Span::styled(
            format!("  {:<nw$}", truncate_w(&format!("${}", s.name), nw)),
            Style::default().fg(th::accent()).add_modifier(Modifier::BOLD),
        )];
        for (kind, tag) in [(AgentKind::Claude, "claude"), (AgentKind::Codex, "codex"), (AgentKind::Antigravity, "agy")] {
            let st =
                if s.agents.contains(&kind) { Style::default().fg(th::agent(&kind.to_string())) } else { Style::default().fg(th::faint()) };
            let txt = if s.agents.contains(&kind) { tag.to_string() } else { "·".to_string() };
            spans.push(Span::styled(format!("  {txt:<6}"), st));
        }
        let used: usize = spans.iter().map(|x| x.content.width()).sum();
        let desc = if s.description.is_empty() { "—".to_string() } else { s.description.clone() };
        spans.push(Span::styled(format!("  {}", truncate_w(&desc, w.saturating_sub(used + 3))), Style::default().fg(th::muted())));
        l.push(Line::from(spans));
    }
    l
}

/// Rows of the `/theme` picker: each theme drawn in its own colours, then a live sample.
pub(super) fn theme_picker_lines(tp: &ThemePick, height: usize, width: usize) -> Vec<Line<'static>> {
    let n = th::themes().len() + 1;
    let list_h = height.saturating_sub(4).max(3).min(n);
    let first = tp.sel.saturating_sub(list_h - 1).min(n - list_h);
    let mut l = vec![Line::from(vec![
        Span::styled("  Theme", bold()),
        Span::styled("  · ↑↓ j/k preview on the whole terminal · Enter keep · Esc cancel", dim()),
    ])];
    let sb = th::second_brain().map(|i| th::themes()[i].label.as_ref()).unwrap_or("—");
    for row in first..first + list_h {
        let selected = row == tp.sel;
        let mark = if selected { "› " } else { "  " };
        let name_st = if selected {
            Style::default().fg(th::text()).bg(th::sel()).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(th::text())
        };
        let mut spans = vec![Span::styled(format!("  {mark}"), Style::default().fg(th::accent()))];
        if row == 0 {
            spans.push(Span::styled(format!("{:<26}", "follow second-brain"), name_st));
            spans.push(Span::styled(format!("  currently {sb}"), dim()));
        } else {
            let t = &th::themes()[row - 1];
            spans.push(Span::styled(format!("{:<26}", t.label), name_st));
            // swatch in the theme's own colours: text sample, then accent / ok / warn / error / agents
            let bg = th::hex(&t.bg);
            spans.push(Span::raw("  "));
            spans.push(Span::styled(" Aa ", Style::default().fg(th::hex(&t.text)).bg(bg)));
            for c in [&t.accent, &t.ok, &t.warn, &t.due, &t.session, &t.concept] {
                spans.push(Span::styled("██", Style::default().fg(th::hex(c)).bg(bg)));
            }
            spans.push(Span::styled(" ", Style::default().bg(bg)));
        }
        l.push(Line::from(spans));
    }
    // sample of the conversation in the previewed theme
    let band = Style::default().bg(th::panel());
    let sample = " › Refactor the parser and add tests ";
    l.push(Line::from(vec![
        Span::styled(sample.to_string(), band.fg(th::text()).add_modifier(Modifier::BOLD)),
        Span::styled(" ".repeat(width.saturating_sub(sample.width()).min(20)), band),
    ]));
    l.push(Line::from(vec![
        Span::styled("● claude-opus-high", Style::default().fg(th::agent("claude")).add_modifier(Modifier::BOLD)),
        Span::styled("  ▸ Bash cargo test  ", dim()),
        Span::styled("████████", Style::default().fg(th::ok())),
        Span::styled("░░░░", Style::default().fg(th::faint())),
        Span::styled(" 68%  ", Style::default().fg(th::ok()).add_modifier(Modifier::BOLD)),
        Span::styled("parse()", Style::default().fg(th::tone()).bg(th::panel())),
        Span::styled("  ✓ 4 s", Style::default().fg(th::ok())),
        Span::styled("  ✗ denied", Style::default().fg(th::warn())),
    ]));
    l
}

/// `/models`: each CLI's native models and the efforts they accept.
pub(super) fn models_lines(c: &crate::catalog::Catalog, w: usize) -> Vec<Line<'static>> {
    let mut l = vec![Line::from(vec![
        Span::styled("  Native models", bold()),
        Span::styled(
            format!("  · listed {} · /model <agent>/<model>/<effort> to force one · /models refresh", store::ago(c.fetched_at)),
            dim(),
        ),
    ])];
    for kind in [AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity] {
        let ms: Vec<&crate::catalog::ModelInfo> = c.models.iter().filter(|m| m.agent == kind).collect();
        if ms.is_empty() {
            continue;
        }
        l.push(Line::raw(""));
        l.push(Line::styled(
            format!("  {}", agents_text(&[kind])),
            Style::default().fg(th::agent(&kind.to_string())).add_modifier(Modifier::BOLD),
        ));
        let iw = ms.iter().map(|m| m.id.width()).max().unwrap_or(4);
        for m in ms {
            let efforts = if m.efforts.is_empty() {
                "effort in the model id".to_string()
            } else {
                m.efforts
                    .iter()
                    .map(|e| if m.default_effort.as_deref() == Some(e.as_str()) { format!("{e}*") } else { e.clone() })
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let mut spans = vec![
                Span::styled(format!("    {:<iw$}{} ", m.id, if m.default { " ◆" } else { "  " }), Style::default().fg(th::text())),
                Span::styled(format!("{efforts}  "), Style::default().fg(th::accent())),
            ];
            let used: usize = spans.iter().map(|s| s.content.width()).sum();
            let desc = if m.description.is_empty() { m.label.clone() } else { m.description.clone() };
            spans.push(Span::styled(truncate_w(&desc, w.saturating_sub(used + 1)), dim()));
            l.push(Line::from(spans));
        }
    }
    l.push(Line::styled("  ◆ CLI default model · * default effort", dim()));
    for e in &c.errors {
        l.push(Line::styled(format!("  ! {e}"), Style::default().fg(th::warn())));
    }
    l
}

/// "↳ profiles" drawing on the windows above, and "⊘ …" for those routing skips.
pub(super) fn profile_lines(ps: &[&&Profile], qs: &[crate::quotas::AgentQuota], threshold: f64, w: usize) -> Vec<Line<'static>> {
    let (out, ok): (Vec<&&Profile>, Vec<&&Profile>) =
        ps.iter().copied().partition(|p| crate::limits::for_profile(p, qs).is_some_and(|q| q.min_remaining < threshold));
    let mut l = vec![];
    if !ok.is_empty() {
        let ids: Vec<&str> = ok.iter().map(|p| p.id.as_str()).collect();
        l.extend(prefixed(&ids.join(" · "), "    ↳ ", w, dim()));
    }
    if !out.is_empty() {
        let ids: Vec<&str> = out.iter().map(|p| p.id.as_str()).collect();
        l.extend(prefixed(&format!("{} — skipped by routing until reset", ids.join(" · ")), "    ⊘ ", w, Style::default().fg(th::due())));
    }
    l
}

/// Body of the trust question.
pub(super) fn switch_lines(ask: &SwitchAsk, w: usize) -> Vec<Line<'static>> {
    let mut out = vec![];
    for (i, t) in ask.text.iter().enumerate() {
        let st = if i == 0 { Style::default().fg(th::text()).add_modifier(Modifier::BOLD) } else { dim() };
        out.extend(wrap_line(&format!(" {t}"), w, st));
    }
    out.push(Line::raw(""));
    for (k, (_, o)) in ask.opts.iter().enumerate() {
        let (mark, st) = if k == ask.sel {
            ("›", Style::default().fg(th::accent()).add_modifier(Modifier::BOLD))
        } else {
            (" ", Style::default().fg(th::text()))
        };
        out.push(Line::styled(format!(" {mark} {}. {o}", k + 1), st));
    }
    out.push(Line::styled(" ↑↓ choose · Enter confirm · 1-9 · Esc cancel", dim()));
    out
}

pub(super) fn trust_lines(env: &Env, sel: usize, w: usize) -> Vec<Line<'static>> {
    let mut out = vec![
        Line::styled(
            format!(" {}", truncate_w(&tilde(&env.cwd), w.saturating_sub(1))),
            Style::default().fg(th::text()).add_modifier(Modifier::BOLD),
        ),
        Line::styled(" miso has not opened this folder before. Agents will read, edit and run commands here:", dim()),
        Line::styled(" only trust a folder whose files you know.", dim()),
        Line::raw(""),
    ];
    for (k, o) in ["Yes, trust this folder (remembered)", "No, read-only for now"].iter().enumerate() {
        let (mark, st) = if k == sel {
            ("›", Style::default().fg(th::accent()).add_modifier(Modifier::BOLD))
        } else {
            (" ", Style::default().fg(th::text()))
        };
        out.push(Line::styled(format!(" {mark} {}. {o}", k + 1), st));
    }
    out.push(Line::styled(" ↑↓ choose · Enter confirm · 1 2 · Esc no", dim()));
    out
}

/// Rows of the `/statusline` editor.
pub(super) fn status_pick_lines(sp: &StatusPick, height: usize) -> Vec<Line<'static>> {
    let n = sp.rows.len();
    let list_h = height.saturating_sub(2).clamp(3, n);
    let first = sp.sel.saturating_sub(list_h - 1).min(n - list_h);
    let more = if list_h < n { format!("  ({}/{n})", sp.sel + 1) } else { String::new() };
    let mut out = vec![Line::from(vec![
        Span::styled(" Status line", bold()),
        Span::styled(format!("  · the bottom bar previews your choice{more}"), dim()),
    ])];
    for (i, (name, on)) in sp.rows.iter().enumerate().skip(first).take(list_h) {
        let what = STATUS_ITEMS.iter().find(|(n, _)| n == name).map(|(_, d)| *d).unwrap_or("");
        let st = if i == sp.sel {
            Style::default().fg(th::text()).bg(th::sel()).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(th::text())
        };
        let mark = if *on { "[x]" } else { "[ ]" };
        out.push(Line::from(vec![
            Span::styled(format!(" {mark} {name:<9}"), st),
            Span::styled(format!(" {what}"), if i == sp.sel { Style::default() } else { dim() }),
        ]));
    }
    out.push(Line::styled(" ↑↓ move · Space show/hide · Shift-↑↓ reorder · r default · Enter save · Esc cancel", dim()));
    out
}
