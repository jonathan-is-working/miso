use super::*;

/// `insert_before` writes every cell, including the one hidden behind a double-width
/// character (emoji, CJK) although the terminal already advanced two columns: the rest of
/// the row would shift right. Emptying those cells makes them print nothing.
pub(super) fn hide_wide_tails(buf: &mut ratatui::buffer::Buffer) {
    let a = buf.area;
    for y in a.top()..a.bottom() {
        let mut x = a.left();
        while x < a.right() {
            let w = buf[(x, y)].symbol().width().max(1) as u16;
            for k in 1..w {
                if x + k < a.right() {
                    buf[(x + k, y)].set_symbol("");
                }
            }
            x += w;
        }
    }
}

pub(super) fn draw(f: &mut Frame, c: &Chat, env: &Env) {
    let area = f.area();
    let [main, status] = Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(area);
    let inner_w = main.width.saturating_sub(6).max(1) as usize;
    let input_lines = char_wrap(&c.input, inner_w);
    let rows = input_lines.len().clamp(1, 6) as u16;
    let [live, input] = Layout::vertical([Constraint::Fill(1), Constraint::Length(rows + 2)]).areas(main);
    f.render_widget(Clear, area);
    f.render_widget(Block::default().style(base()), area);
    let frame = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() / 90) as usize;
    let spin = SPINNER[frame % SPINNER.len()];
    let width = main.width as usize;

    // live area (bottom-aligned): completion list, or what is being produced
    let mut live_lines: Vec<Line> = vec![];
    if let Some(r) = c.approvals.front() {
        // permission request: a framed panel above the input, like the native CLIs
        let lines = approval_lines(r, &c.approval_options(), c.approval_sel, width.saturating_sub(4), c.approvals.len() - 1);
        let h = (lines.len() as u16 + 2).min(live.height);
        let rect = Rect { y: live.y + live.height - h, height: h, ..live };
        let title = Span::styled(
            format!(" {} wants to {} ", c.agent_running(), approval_verb(&r.tool)),
            Style::default().fg(th::warn()).add_modifier(Modifier::BOLD),
        );
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(th::warn()))
            .title(title);
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        f.render_widget(Paragraph::new(lines), inner);
    } else if let Some(ask) = &c.switch_ask {
        let lines = switch_lines(ask, width.saturating_sub(4));
        let h = (lines.len() as u16 + 2).min(live.height);
        let rect = Rect { y: live.y + live.height - h, height: h, ..live };
        let title =
            Span::styled(" Switch to a model with another context window? ", Style::default().fg(th::warn()).add_modifier(Modifier::BOLD));
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(th::warn()))
            .title(title);
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        f.render_widget(Paragraph::new(lines), inner);
    } else if let Some(sel) = c.trust_ask {
        let lines = trust_lines(env, sel, width.saturating_sub(4));
        let h = (lines.len() as u16 + 2).min(live.height);
        let rect = Rect { y: live.y + live.height - h, height: h, ..live };
        let title = Span::styled(" Do you trust the files in this folder? ", Style::default().fg(th::warn()).add_modifier(Modifier::BOLD));
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(th::warn()))
            .title(title);
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        f.render_widget(Paragraph::new(lines), inner);
    } else if let Some(sel) = c.wt_ask {
        let lines = worktree::ask_lines(sel, width.saturating_sub(4));
        let h = (lines.len() as u16 + 2).min(live.height);
        let rect = Rect { y: live.y + live.height - h, height: h, ..live };
        let title =
            Span::styled(" Run this conversation in its own git worktree? ", Style::default().fg(th::warn()).add_modifier(Modifier::BOLD));
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(th::warn()))
            .title(title);
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        f.render_widget(Paragraph::new(lines), inner);
    } else if let Some(ap) = &c.agent_pick {
        let cat = c.catalog.lock().ok();
        let qs = c.quotas.lock().ok();
        live_lines = agentpick::lines(ap, cat.as_deref().and_then(|g| g.as_ref()), qs.as_deref().and_then(|g| g.as_deref()), width);
    } else if let Some(sp) = &c.status_pick {
        live_lines = status_pick_lines(sp, live.height as usize);
    } else if let Some(mp) = &c.model_pick {
        live_lines = modelpick::lines(mp, live.height as usize, width);
    } else if let Some(tp) = &c.theme_pick {
        live_lines = theme_picker_lines(tp, live.height as usize, width);
    } else if let Some(p) = &c.popup {
        let n = p.items.len();
        let first = p.sel.saturating_sub(POPUP_ROWS - 1).min(n.saturating_sub(POPUP_ROWS));
        let lw = p.items.iter().map(|i| i.label.width()).max().unwrap_or(0).min(36);
        for (i, it) in p.items.iter().enumerate().skip(first).take(POPUP_ROWS) {
            let selected = i == p.sel;
            let st = if selected {
                Style::default().fg(th::text()).bg(th::sel()).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(th::accent())
            };
            let label = format!(" {} ", pad_w(&truncate_w(&it.label, lw), lw));
            let detail_w = width.saturating_sub(label.width() + 2);
            live_lines.push(Line::from(vec![
                Span::styled(label, st),
                Span::styled(format!(" {}", truncate_w(&it.detail, detail_w)), if selected { Style::default() } else { dim() }),
            ]));
        }
        let pos = if n > POPUP_ROWS { format!(" {}/{n} ·", p.sel + 1) } else { String::new() };
        live_lines.push(Line::styled(format!("{pos} ↑↓ choose · Tab complete · Enter accept · Esc close"), dim()));
    } else {
        match &c.phase {
            Phase::Idle => {}
            Phase::Routing { entry, .. } => {
                let t = match c.entries.get(*entry) {
                    Some(Entry::Turn { reply, .. }) => secs(reply.started.elapsed()),
                    _ => String::new(),
                };
                let line = if c.spinner_on {
                    vec![
                        Span::styled(format!("{spin} {}…", c.verb(*entry)), Style::default().fg(th::warn()).add_modifier(Modifier::BOLD)),
                        Span::styled(format!(" · routing: reading quotas · {t} · {} cancel", c.stop_key()), dim()),
                    ]
                } else {
                    vec![
                        Span::styled(format!("{spin} routing"), Style::default().fg(th::warn())),
                        Span::styled(format!(" · reading quotas and choosing the agent · {t} · {} cancel", c.stop_key()), dim()),
                    ]
                };
                live_lines.push(Line::from(line));
            }
            Phase::Guard { .. } => {
                live_lines.push(Line::from(vec![
                    Span::styled(format!("{spin} "), Style::default().fg(th::warn())),
                    Span::styled(format!("checking the files · {} stop", c.stop_key()), dim()),
                ]));
            }
            Phase::Fan(fan) => {
                // one line per critic while they run: their output is written out whole at the end
                for m in &fan.book.members {
                    let Some(Entry::Turn { reply, .. }) = c.entries.get(m.entry) else { continue };
                    let id = reply.decision.as_ref().map(|d| d.profile.id.clone()).unwrap_or_default();
                    let n_tools = reply.parts.iter().filter(|p| matches!(p, Part::Tool(_))).count();
                    let what = match (m.ended, reply.state) {
                        (true, State::Done) => "done".to_string(),
                        (true, _) => "stopped".to_string(),
                        _ if reply.streaming => "writing".to_string(),
                        _ if n_tools > 0 => format!("reading ({n_tools} action{})", if n_tools > 1 { "s" } else { "" }),
                        _ => "thinking".to_string(),
                    };
                    let mark = if m.ended { "✓".to_string() } else { spin.to_string() };
                    live_lines.push(Line::from(vec![
                        Span::styled(format!("{mark} ◇ critic {id}"), Style::default().fg(th::warn())),
                        Span::styled(format!(" · {what}"), dim()),
                    ]));
                }
                live_lines.push(Line::styled(format!("  {} · {} stop", secs(fan.started.elapsed()), c.stop_key()), dim()));
            }
            Phase::Info { what, started, .. } => {
                live_lines.push(Line::from(vec![
                    Span::styled(format!("{spin} "), Style::default().fg(th::warn())),
                    Span::styled(format!("{what} · {}", secs(started.elapsed())), dim()),
                ]));
            }
            Phase::Shell(j) => {
                let keep = live.height.saturating_sub(1) as usize;
                let tail: Vec<&str> = j.output.lines().rev().take(keep).collect();
                for l in tail.into_iter().rev() {
                    live_lines.push(Line::styled(format!("  {}", truncate_w(l, width.saturating_sub(2))), dim()));
                }
                live_lines.push(Line::from(vec![
                    Span::styled(format!("{spin} ! "), Style::default().fg(th::tone())),
                    Span::styled(format!("{} · {} · {} stop", truncate_w(&j.cmd, 60), secs(j.started.elapsed()), c.stop_key()), dim()),
                ]));
            }
            Phase::Running(job) => {
                if let Some(Entry::Turn { reply, .. }) = c.entries.get(job.entry) {
                    // what is not in the scrollback yet: running commands, the text being streamed
                    let mut lines: Vec<Line> = vec![];
                    let mut i = reply.committed;
                    while i < reply.parts.len() {
                        let end = segment_end(&reply.parts, i, c.tools_full);
                        match &reply.parts[i..end] {
                            [Part::Text(t)] => {
                                let done = if i == reply.committed { reply.text_lines } else { 0 };
                                lines.extend(markdown::render(t, width, "  ", &c.root).into_iter().skip(done))
                            }
                            seg => lines.extend(render_segment(seg, width, &c.root, c.tools_full, Some(spin))),
                        }
                        i = end;
                    }
                    // the plan stays visible under the work, updated in place (as in Codex)
                    let plan = if reply.plan.is_empty() { vec![] } else { render_plan(&reply.plan, width) };
                    let keep = (live.height as usize).saturating_sub(2 + plan.len().min(8));
                    let skip = lines.len().saturating_sub(keep);
                    live_lines.extend(lines.into_iter().skip(skip));
                    let pskip = plan.len().saturating_sub(8);
                    live_lines.extend(plan.into_iter().skip(pskip));
                    let id = reply.decision.as_ref().map(|d| d.profile.id.clone()).unwrap_or_default();
                    let n_tools = reply.parts.iter().filter(|p| matches!(p, Part::Tool(_))).count();
                    let what = if reply.streaming {
                        "writing".to_string()
                    } else if n_tools > 0 {
                        format!("working ({n_tools} action{})", if n_tools > 1 { "s" } else { "" })
                    } else {
                        "thinking".to_string()
                    };
                    let stop = if job.interrupt.is_some() { "stopping…".to_string() } else { format!("{} stop", c.stop_key()) };
                    if c.spinner_on {
                        // Miso's verb, in the agent's colour; what really happens stays beside it
                        let acts =
                            if n_tools > 0 { format!(" · {n_tools} action{}", if n_tools > 1 { "s" } else { "" }) } else { String::new() };
                        // a pass of a reviewed turn says its role: "judge claude-sonnet… 12 s"
                        let (lead, who) = match reply.role.filter(|r| *r != crate::fusion::Role::Main) {
                            Some(r) => (format!("{spin} {r}"), format!(" {id}…")),
                            None => (format!("{spin} {}…", c.verb(job.entry)), format!(" · {id}")),
                        };
                        live_lines.push(Line::from(vec![
                            Span::styled(lead, Style::default().fg(th::agent(&agents_text(&[job.kind]))).add_modifier(Modifier::BOLD)),
                            Span::styled(who, Style::default().fg(th::text())),
                            Span::styled(format!("{acts} · {} · {stop}", secs(reply.started.elapsed())), dim()),
                        ]));
                    } else {
                        let role = reply.role.filter(|r| *r != crate::fusion::Role::Main).map(|r| format!("{r} ")).unwrap_or_default();
                        live_lines.push(Line::from(vec![
                            Span::styled(format!("{spin} {role}{id}"), Style::default().fg(th::ok())),
                            Span::styled(format!(" · {what} · {} · {stop}", secs(reply.started.elapsed())), dim()),
                        ]));
                    }
                }
            }
        }
        for q in c.queue.iter().take(3) {
            live_lines.push(Line::from(vec![
                Span::styled("  ↳ ", Style::default().fg(th::tone())),
                Span::styled(truncate_w(&q.replace('\n', " "), width.saturating_sub(22)), Style::default().fg(th::text())),
                Span::styled("  queued", dim()),
            ]));
        }
        if c.queue.len() > 3 {
            live_lines.push(Line::styled(format!("    … {} more queued", c.queue.len() - 3), dim()));
        }
        if !c.queue.is_empty() {
            live_lines
                .push(Line::styled("    sent when the agent is done · Alt-↑ edit the last one · Esc stops and gives them back", dim()));
        }
        for p in &c.images {
            live_lines.push(Line::from(vec![
                Span::styled("  ▣ ", Style::default().fg(th::accent())),
                Span::styled(p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), Style::default().fg(th::text())),
                Span::styled("  attached · Backspace on an empty line removes it", dim()),
            ]));
        }
        if let Some(q) = &c.search {
            let found = q.at.map(|i| c.history[i].replace('\n', " ")).unwrap_or_else(|| {
                if q.query.is_empty() {
                    String::new()
                } else {
                    "no match".into()
                }
            });
            live_lines.push(Line::from(vec![
                Span::styled("  search history: ", Style::default().fg(th::accent())),
                Span::styled(format!("{}▏", q.query), bold()),
                Span::styled(
                    format!("  {}", truncate_w(&found, width.saturating_sub(q.query.width() + 24))),
                    Style::default().fg(th::text()),
                ),
            ]));
            live_lines.push(Line::styled("    Ctrl-R older · Enter take it · Esc cancel", dim()));
        }
        if let Some((m, err)) = &c.flash {
            let color = if *err {
                th::due()
            } else if m.starts_with("copied") {
                th::ok()
            } else {
                th::warn()
            };
            if m.starts_with("copied") {
                // the copy feedback sits on the right, just above the input box
                live_lines.push(Line::styled(format!("✓ {m} "), Style::default().fg(color)).alignment(ratatui::layout::Alignment::Right));
            } else {
                live_lines.push(Line::styled(m.clone(), Style::default().fg(color)));
            }
        }
    }
    let skip = live_lines.len().saturating_sub(live.height as usize);
    let shown: Vec<Line> = live_lines.into_iter().skip(skip).collect();
    let pad = (live.height as usize).saturating_sub(shown.len()) as u16;
    f.render_widget(Paragraph::new(shown), Rect { y: live.y + pad, height: live.height - pad, ..live });

    // input box
    // a plain neutral grey, whatever the theme (dimmer while an agent works)
    let color = if c.busy() { th::faint() } else { ratatui::style::Color::Rgb(0x80, 0x80, 0x80) };
    // lines above and below only: a message on several lines is selected and copied without
    // side borders
    let block = Block::default().borders(Borders::TOP | Borders::BOTTOM).border_style(Style::default().fg(color));
    let ib = block.inner(input);
    f.render_widget(block, input);
    let (cx, cy) = char_cursor(&c.input[..c.cursor], inner_w);
    let first = cy.saturating_sub(ib.height.saturating_sub(1) as usize);
    let text_area = Rect { x: ib.x + 2, width: ib.width.saturating_sub(2), ..ib };
    f.render_widget(Paragraph::new(Span::styled("›", Style::default().fg(color).add_modifier(Modifier::BOLD))), Rect { width: 2, ..ib });
    if c.input.is_empty() {
        let normal = c.vim_on && c.vim.mode == vim::Mode::Normal;
        let ph = match c.forced_label(env) {
            _ if !c.approvals.is_empty() => "Answer above with 1 · 2 · 3 (Esc: no), or type your next message".to_string(),
            _ if matches!(&c.phase, Phase::Running(j) if j.ctl.is_some()) => {
                format!("Enter: tell {} now (added to its turn) · Tab: queue for after", c.agent_running())
            }
            _ if c.busy() => "Type your next message: it is queued until the agent is done".to_string(),
            _ if normal => "-- NORMAL --  i insert · : command · k history · Enter send".to_string(),
            None => "Message, /command, @file, $skill or !shell".to_string(),
            Some(l) => format!("Message — forced {l} (/model auto to route again)"),
        };
        f.render_widget(Paragraph::new(Line::styled(ph, dim())), text_area);
    } else {
        let shown: Vec<Line> = input_lines.iter().skip(first).take(ib.height as usize).map(|l| Line::raw(l.clone())).collect();
        f.render_widget(Paragraph::new(shown), text_area);
    }
    f.set_cursor_position(Position { x: text_area.x + cx as u16, y: text_area.y + (cy - first) as u16 });

    // status line (items chosen with /statusline; the editor previews its choice)
    let items: Vec<String> = match &c.status_pick {
        Some(sp) => sp.rows.iter().filter(|r| r.1).map(|r| r.0.clone()).collect(),
        None => c.status_items.clone(),
    };
    let (left, right) = status_text(c, env, &items);
    // vim mode pill, as in second-brain's dashboard
    let mut spans: Vec<Span> = vec![];
    if c.vim_on {
        let (label, color) = match c.vim.mode {
            vim::Mode::Normal => (" NORMAL ", th::accent()),
            vim::Mode::Insert => (" INSERT ", th::ok()),
        };
        spans.push(Span::styled(label, Style::default().fg(th::bg()).bg(color).add_modifier(Modifier::BOLD)));
        let pend = c.vim.pending_text();
        if !pend.is_empty() {
            spans.push(Span::styled(format!(" {pend}"), Style::default().fg(th::warn()).add_modifier(Modifier::BOLD)));
        }
    }
    let used: usize = spans.iter().map(|s| s.content.width()).sum();
    let right = right.as_str();
    let pad = (status.width as usize).saturating_sub(used + left.width() + right.width());
    if pad > 0 {
        spans.extend([Span::styled(left, dim()), Span::raw(" ".repeat(pad)), Span::styled(right, Style::default().fg(th::faint()))]);
    } else {
        spans.push(Span::styled(truncate_w(&left, (status.width as usize).saturating_sub(used)), dim()));
    }
    let line = Line::from(spans);
    f.render_widget(Paragraph::new(line).style(Style::default().bg(th::panel()).fg(th::muted())), status);
}

/// Miso's words while an agent works: a little screen robot with a plant on its head
/// (garden and robot verbs, one word each; cosmetic: what really happens stays beside it).
pub(super) const VERBS: [&str; 30] = [
    "Watering",
    "Budding",
    "Unfurling",
    "Rooting",
    "Pruning",
    "Grafting",
    "Repotting",
    "Mulching",
    "Composting",
    "Leafing",
    "Blossoming",
    "Ripening",
    "Foraging",
    "Weeding",
    "Seeding",
    "Trellising",
    "Soldering",
    "Rewiring",
    "Pixeling",
    "Defragging",
    "Recharging",
    "Calibrating",
    "Beeping",
    "Whirring",
    "Blinking",
    "Humming",
    "Tidying",
    "Fiddling",
    "Nudging",
    "Polishing",
];

/// Items of the status line: name, what it shows.
pub(super) const STATUS_ITEMS: [(&str, &str); 10] = [
    ("folder", "project folder name"),
    ("branch", "git branch"),
    ("model", "auto, or the forced agent/model"),
    ("mode", "permission mode (edits, auto, plan)"),
    ("dirs", "extra directories (/add-dir)"),
    ("context", "context left of the last agent"),
    ("sessions", "agents with an open session"),
    ("last", "model that answered last"),
    ("tokens", "tokens used in this conversation"),
    ("hints", "key hints, on the right"),
];

pub(super) const STATUS_DEFAULT: [&str; 7] = ["folder", "model", "mode", "dirs", "context", "sessions", "hints"];

/// Path with the home directory shown as `~`.
pub(super) fn tilde(p: &std::path::Path) -> String {
    let s = p.display().to_string();
    let home = std::env::var("HOME").unwrap_or_default();
    match s.strip_prefix(&home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
        _ => s,
    }
}

/// Current git branch (short commit when detached), read from `.git/HEAD` without running git.
pub(super) fn git_branch(cwd: &std::path::Path) -> Option<String> {
    for d in cwd.ancestors() {
        let g = d.join(".git");
        let head = if g.is_dir() {
            g.join("HEAD")
        } else if g.is_file() {
            // worktree: "gitdir: <path>"
            let t = std::fs::read_to_string(&g).ok()?;
            let gd = std::path::PathBuf::from(t.trim().strip_prefix("gitdir:")?.trim());
            (if gd.is_absolute() { gd } else { d.join(gd) }).join("HEAD")
        } else {
            continue;
        };
        let t = std::fs::read_to_string(head).ok()?;
        let t = t.trim();
        return Some(match t.strip_prefix("ref: refs/heads/") {
            Some(b) => b.to_string(),
            None => t.chars().take(7).collect(),
        });
    }
    None
}

/// (left, right) text of the status line for these items.
pub(super) fn status_text(c: &Chat, env: &Env, items: &[String]) -> (String, String) {
    let mut parts: Vec<String> = vec![];
    let mut right = String::new();
    for it in items {
        let v = match it.as_str() {
            "folder" => {
                Some(std::path::Path::new(&env.project).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or(env.project.clone()))
            }
            "branch" => c.branch.clone(),
            "model" => Some(match (&c.lock, c.mode_text(env)) {
                (_, Some(f)) => f,
                (Some((a, m)), None) => format!("locked {}", family_label(*a, m.as_deref())),
                (None, None) => "auto".into(),
            }),
            "mode" => Some(format!("{} · {}", mode_label(&c.permissions), c.tier.label())),
            "dirs" => (!c.add_dirs.is_empty()).then(|| format!("+{} dir", c.add_dirs.len())),
            "context" => c
                .entries
                .iter()
                .rev()
                .find_map(|e| match e {
                    Entry::Turn { reply, .. } if !reply.aside => reply.decision.as_ref().map(|d| d.profile.agent),
                    _ => None,
                })
                .and_then(|k| c.sessions[k as usize].as_ref())
                .and_then(|s| match s.ctx {
                    (Some(u), Some(w)) if w > 0 => Some(format!("{}% context left", 100u64.saturating_sub(u * 100 / w))),
                    _ => None,
                }),
            "sessions" => {
                let v: Vec<String> = c.sessions.iter().flatten().map(|s| agents_text(&[s.profile.agent])).collect();
                (!v.is_empty()).then(|| format!("sessions: {}", v.join(", ")))
            }
            "last" => c.entries.iter().rev().find_map(|e| match e {
                Entry::Turn { reply, .. } => reply.model.clone().or_else(|| reply.decision.as_ref().map(|d| d.profile.id.clone())),
                _ => None,
            }),
            "tokens" => {
                let n: u64 = c
                    .entries
                    .iter()
                    .filter_map(|e| match e {
                        Entry::Turn { reply, .. } => Some(reply.usage.input_tokens.unwrap_or(0) + reply.usage.output_tokens.unwrap_or(0)),
                        _ => None,
                    })
                    .sum();
                (n > 0).then(|| format!("{} tokens", tokens(n)))
            }
            "hints" => {
                right = "/help · Shift-Tab mode · Ctrl-F tier · Ctrl-R search ".into();
                None
            }
            _ => None,
        };
        if let Some(v) = v {
            parts.push(v);
        }
    }
    let left = if parts.is_empty() { String::new() } else { format!(" {}", parts.join(" · ")) };
    (left, right)
}

pub(super) fn truncate_w(s: &str, w: usize) -> String {
    if s.width() <= w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut x = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if x + cw + 1 > w {
            break;
        }
        out.push(ch);
        x += cw;
    }
    out.push('…');
    out
}

pub(super) fn pad_w(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(s.width())))
}

/// Character wrap used for the input box (the cursor follows the same rule).
pub(super) fn char_wrap(chars: &[char], w: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut x = 0;
    for &ch in chars {
        if ch == '\n' {
            out.push(String::new());
            x = 0;
            continue;
        }
        let cw = ch.width().unwrap_or(0);
        if x + cw > w {
            out.push(String::new());
            x = 0;
        }
        out.last_mut().expect("non-empty").push(ch);
        x += cw;
    }
    out
}

pub(super) fn char_cursor(before: &[char], w: usize) -> (usize, usize) {
    let (mut x, mut y) = (0, 0);
    for &ch in before {
        if ch == '\n' {
            x = 0;
            y += 1;
            continue;
        }
        let cw = ch.width().unwrap_or(0);
        if x + cw > w {
            x = 0;
            y += 1;
        }
        x += cw;
    }
    if x >= w {
        (0, y + 1)
    } else {
        (x, y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_chars_do_not_shift_inserted_rows() {
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 6, 1));
        buf.set_string(0, 0, "🟡ab", Style::default());
        hide_wide_tails(&mut buf);
        let syms: Vec<&str> = buf.content.iter().map(|c| c.symbol()).collect();
        assert_eq!(syms, ["🟡", "", "a", "b", " ", " "]);
    }
}
