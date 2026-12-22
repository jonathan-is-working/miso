use super::fusionrun::render_reviewer;
use super::*;

impl Chat {
    /// Save the conversation (finished entries and native sessions).
    pub(super) fn persist(&mut self, env: &Env) {
        let entries: Vec<store::SavedEntry> = self
            .entries
            .iter()
            .filter_map(|e| match e {
                Entry::Shell { cmd, output, code } => {
                    Some(store::SavedEntry::Shell { cmd: cmd.clone(), output: output.clone(), code: *code })
                }
                Entry::Turn { user, skill, reply } if reply.ended() => Some(store::SavedEntry::Turn {
                    user: user.clone(),
                    skill: skill.as_ref().map(|s| s.name.clone()),
                    decision: reply.decision.clone(),
                    notes: reply.notes.clone(),
                    parts: reply.parts.iter().map(Part::save).collect(),
                    state: match reply.state {
                        State::Done => "done",
                        State::Interrupted => "interrupted",
                        _ => "failed",
                    }
                    .into(),
                    error: reply.error.clone(),
                    model: reply.model.clone(),
                    elapsed_ms: reply.elapsed.unwrap_or_default().as_millis() as u64,
                    input_tokens: reply.usage.input_tokens,
                    output_tokens: reply.usage.output_tokens,
                    handed: reply.handed,
                    session: reply.session.clone(),
                    snap: reply.snap.clone(),
                    snap_end: reply.snap_end.clone(),
                    snap_v2: reply.snap_v2,
                    undone: reply.undone,
                    aside: reply.aside,
                    superseded: reply.superseded,
                    review_note: reply.review_note.clone(),
                    chain_id: reply.chain_id.clone(),
                    task_id: reply.task_id.clone(),
                    display: reply.display.clone(),
                    fusion: reply.save_fusion(),
                }),
                _ => None,
            })
            .collect();
        if entries.is_empty() {
            return;
        }
        let title = self
            .entries
            .iter()
            .find_map(|e| match e {
                Entry::Turn { user, skill, .. } => Some(match skill {
                    Some(s) => format!("${} {user}", s.name),
                    None => user.clone(),
                }),
                _ => None,
            })
            .unwrap_or_else(|| "shell commands".into());
        let id = self.chat_id.get_or_insert_with(store::new_id).clone();
        let c = store::SavedChat {
            id,
            project: env.project.clone(),
            cwd: self.cwd(env).display().to_string(),
            created_at: self.created_at,
            updated_at: sessions::now(),
            title: adapters::short(self.title.as_deref().unwrap_or(title.trim()), 100),
            entries,
            sessions: self
                .sessions
                .iter()
                .flatten()
                .map(|s| store::SavedSession { agent: s.profile.agent, id: s.id.clone(), profile: s.profile.clone(), seen: s.seen })
                .collect(),
        };
        if let Err(e) = store::save(&c) {
            self.flash = Some((format!("cannot save the conversation: {e}"), true));
        }
    }

    pub(super) fn list_sessions(&mut self, env: &Env, all: bool, w: usize) {
        let v = store::list(if all { None } else { Some(&env.project) });
        if v.is_empty() {
            self.info(vec![Line::styled(
                if all {
                    "  no saved session".to_string()
                } else {
                    "  no session for this project (/sessions all: every project)".to_string()
                },
                dim(),
            )]);
            return;
        }
        let mut l = vec![Line::styled(format!("  Sessions{}", if all { "" } else { " of this project" }), bold())];
        for c in v.iter().take(30) {
            let current = self.chat_id.as_deref() == Some(c.id.as_str());
            let mut spans = vec![
                Span::styled(format!("  {:<13}", c.id), Style::default().fg(if current { th::ok() } else { th::accent() })),
                Span::styled(format!(" {:<13} {:>3} msg  {:<14} ", store::ago(c.updated_at), c.messages(), c.agents().join(", ")), dim()),
            ];
            let used: usize = spans.iter().map(|s| s.content.width()).sum();
            spans.push(Span::styled(truncate_w(&c.title, w.saturating_sub(used + 1)), Style::default().fg(th::text())));
            l.push(Line::from(spans));
            if all {
                l.push(Line::styled(format!("                {}", c.project), Style::default().fg(th::faint())));
            }
        }
        if v.len() > 30 {
            l.push(Line::styled(format!("  … {} more (miso sessions --all)", v.len() - 30), dim()));
        }
        l.push(Line::styled("  /resume <id> to resume (Tab completes)", dim()));
        self.info(l);
    }

    /// Reopen a saved conversation: transcript shown again, native sessions resumed.
    pub(super) fn resume(&mut self, env: &Env, id: &str) {
        if self.busy() {
            self.flash = Some(("Wait for the reply to finish before resuming a session.".into(), true));
            return;
        }
        let found = if id == "last" {
            store::list(Some(&env.project)).into_iter().next().ok_or("no session for this project".to_string())
        } else {
            store::load(id)
        };
        let c = match found {
            Ok(c) => c,
            Err(e) => {
                self.info(vec![Line::styled(format!("  {e}"), Style::default().fg(th::due()))]);
                return;
            }
        };
        // a conversation saved in a worktree reopens there while it exists
        let mut notice = None;
        match worktree::reopen(&c.cwd, &env.cwd, &worktree::worktrees_dir()) {
            worktree::Reopen::Worktree(p) => self.set_work(env, worktree::open(&p)),
            worktree::Reopen::Missing(p) => {
                self.set_work(env, None);
                notice = Some(format!("─── the worktree {} no longer exists: back in {} ───", tilde(&p), tilde(&env.cwd)));
            }
            worktree::Reopen::Here => self.set_work(env, None),
        }
        let same_dir = c.cwd == self.cwd(env).display().to_string();
        // `snap_end` predates `snap_v2`: a conversation that ever stored one is not legacy
        let any_end_snap = store::any_end_snap(&c.entries);
        self.entries = c
            .entries
            .iter()
            .map(|e| match e {
                store::SavedEntry::Shell { cmd, output, code } => Entry::Shell { cmd: cmd.clone(), output: output.clone(), code: *code },
                store::SavedEntry::Turn {
                    user,
                    skill,
                    decision,
                    notes,
                    parts,
                    state,
                    error,
                    model,
                    elapsed_ms,
                    input_tokens,
                    output_tokens,
                    handed,
                    session,
                    snap,
                    snap_end,
                    snap_v2,
                    undone,
                    aside,
                    superseded,
                    review_note,
                    chain_id,
                    task_id,
                    display,
                    fusion,
                } => {
                    let mut r = Reply::new();
                    r.decision = decision.clone();
                    r.notes = notes.clone();
                    r.parts = parts.iter().map(Part::load).collect();
                    r.state = match state.as_str() {
                        "done" => State::Done,
                        "interrupted" => State::Interrupted,
                        _ => State::Failed,
                    };
                    r.error = error.clone();
                    r.model = model.clone();
                    r.elapsed = Some(Duration::from_millis(*elapsed_ms));
                    r.usage = Usage { input_tokens: *input_tokens, output_tokens: *output_tokens, cost_usd: None };
                    r.handed = *handed;
                    r.session = session.clone();
                    r.snap = snap.clone();
                    r.snap_end = snap_end.clone();
                    r.snap_v2 = *snap_v2 || any_end_snap;
                    r.undone = *undone;
                    r.aside = *aside;
                    r.superseded = *superseded;
                    r.review_note = review_note.clone();
                    r.chain_id = chain_id.clone();
                    r.task_id = task_id.clone();
                    r.display = display.clone();
                    if let Some(f) = fusion {
                        r.load_fusion(f);
                    }
                    let skill = skill.as_ref().map(|n| {
                        self.skills.iter().find(|s| &s.name == n).cloned().unwrap_or(Skill {
                            name: n.clone(),
                            description: String::new(),
                            agents: vec![],
                        })
                    });
                    Entry::Turn { user: user.clone(), skill, reply: r }
                }
            })
            .collect();
        // native sessions belong to the directory they were created in
        self.sessions = [None, None, None, None];
        if same_dir {
            for s in &c.sessions {
                self.sessions[s.agent as usize] = Some(AgentSession {
                    id: s.id.clone(),
                    profile: s.profile.clone(),
                    seen: s.seen.min(self.entries.len()),
                    ctx: (None, None),
                });
            }
        }
        self.chat_id = Some(c.id.clone());
        self.created_at = c.created_at;
        // keep the saved title (it may have been renamed)
        self.title = Some(c.title.clone());
        self.redo.clear();
        self.undo_wait = None;
        (self.route_ctx, self.retry_offer, self.pending_failure) = (None, None, None);

        // the terminal is cleared before the conversation is shown (no mix with what was there)
        self.pending.clear();
        self.wipe = true;
        let mut out = vec![Line::styled(
            format!("─── resuming \"{}\" · {} ───", adapters::short(&c.title, 60), store::ago(c.updated_at)),
            Style::default().fg(th::accent()),
        )];
        out.extend(self.transcript());
        out.push(Line::raw(""));
        out.push(Line::styled(
            if same_dir {
                format!("─── {} message(s) restored; agents resume their native session ───", c.messages())
            } else {
                format!("─── session created in {}: agents will get an excerpt instead of resuming their session ───", c.cwd)
            },
            Style::default().fg(if same_dir { th::accent() } else { th::warn() }),
        ));
        if let Some(n) = notice {
            out.push(Line::styled(n, Style::default().fg(th::warn())));
        }
        if let Some(w) = &self.work {
            out.push(Line::styled(format!("─── worktree {} · branch {} ───", tilde(&w.dir), w.branch), Style::default().fg(th::accent())));
        }
        self.emit(out);
    }

    /// The screen was cleared (full-screen browser): header and conversation drawn again.
    pub(super) fn redraw_all(&mut self, env: &Env) {
        self.welcome(env);
        let out = self.transcript();
        if !out.is_empty() {
            self.emit(out);
        }
    }

    /// The whole conversation rendered for the scrollback (ended turns).
    pub(super) fn transcript(&mut self) -> Vec<Line<'static>> {
        let out = self.conversation_lines(self.w(), true);
        for e in &mut self.entries {
            if let Entry::Turn { reply, .. } = e {
                reply.head_done = true;
                reply.committed = reply.parts.len();
                reply.text_lines = 0;
                reply.foot_done = true;
            }
        }
        out
    }

    /// The whole conversation, rendered at width `w` (also what is still being written);
    /// `feet`: the closing line of a reply still running too.
    pub(super) fn conversation_lines(&self, w: usize, feet: bool) -> Vec<Line<'static>> {
        let mut out = vec![];
        // the line that closes a reviewed turn comes after its last pass
        let last_of =
            |id: &str| self.entries.iter().rposition(|e| matches!(e, Entry::Turn { reply, .. } if reply.chain_id.as_deref() == Some(id)));
        let summary_of = |id: &str| {
            self.entries.iter().find_map(|e| match e {
                Entry::Turn { reply, .. } if reply.chain_id.as_deref() == Some(id) => reply.fusion_summary.clone(),
                _ => None,
            })
        };
        for (n, e) in self.entries.iter().enumerate() {
            match e {
                Entry::Shell { cmd, output, code } => {
                    out.push(Line::raw(""));
                    out.push(Line::from(vec![
                        Span::styled("! ", Style::default().fg(th::tone()).add_modifier(Modifier::BOLD)),
                        Span::styled(cmd.clone(), bold()),
                    ]));
                    let all: Vec<&str> = output.lines().collect();
                    for l in &all[all.len().saturating_sub(20)..] {
                        out.extend(prefixed(l, "  ", w, dim()));
                    }
                    out.push(Line::styled(format!("  code {}", code.map(|c| c.to_string()).unwrap_or("?".into())), dim()));
                }
                Entry::Turn { user, skill, reply } => {
                    // a judge or a critic: one line, or its verdict in full (Ctrl-T)
                    if matches!(reply.role, Some(crate::fusion::Role::Judge | crate::fusion::Role::Critic)) {
                        out.extend(render_reviewer(reply, self.passes_open));
                    } else {
                        let shown = match (&reply.display, skill) {
                            (Some(d), _) => d.clone(),
                            (None, Some(s)) => format!("${} {user}", s.name).trim_end().to_string(),
                            (None, None) => user.clone(),
                        };
                        out.extend(render_user(&shown, w));
                        out.extend(render_head(reply, w));
                        let mut i = 0;
                        while i < reply.parts.len() {
                            let end = segment_end(&reply.parts, i, self.tools_full);
                            out.extend(render_segment(&reply.parts[i..end], w, &self.root, self.tools_full, None));
                            i = end;
                        }
                        if feet || reply.ended() {
                            out.extend(render_foot(reply, w));
                        }
                    }
                    let closing = match reply.chain_id.as_deref() {
                        Some(id) if last_of(id) == Some(n) => summary_of(id),
                        None => reply.fusion_summary.clone(),
                        _ => None,
                    };
                    if let Some(text) = closing {
                        out.push(Line::raw(""));
                        out.push(Line::styled(format!("  {text}"), dim().add_modifier(Modifier::BOLD)));
                    }
                }
            }
        }
        out
    }

    /// Reopen the latest agent session in its native interactive UI (permissions,
    /// slash commands…). miso's transcript does not see what happens there.
    pub(super) fn open_native(&mut self, env: &Env, terminal: &mut DefaultTerminal) {
        let last = self.entries.iter().rev().find_map(|e| match e {
            Entry::Turn { reply, .. } => reply.decision.as_ref().map(|d| d.profile.agent),
            _ => None,
        });
        let Some(s) = last.and_then(|k| self.sessions[k as usize].as_ref()) else {
            self.flash = Some(("No agent session to open: send a message first.".into(), true));
            return;
        };
        let kind = s.profile.agent;
        let Some(exe) = registry::resolve_exe(env.cfg.cli.for_agent(kind)) else {
            self.flash = Some((format!("{kind} executable not found"), true));
            return;
        };
        let args = adapters::native_resume_args(&s.profile, &s.id);
        let id = s.id.clone();
        leave_term(terminal);
        println!("── miso: {kind} session {id} in its native TUI. Quit it to come back to the conversation. ──");
        let r = std::process::Command::new(&exe).args(&args).current_dir(self.cwd(env)).status();
        match init_term() {
            Ok(t) => {
                *terminal = t;
                self.fill = Some(0);
                self.header = Some(0);
                self.img_key = None;
                self.welcome(env);
            }
            Err(e) => {
                eprintln!("miso: {e}");
                std::process::exit(2);
            }
        }
        let note = match r {
            Ok(_) => format!("── back from {kind}'s native TUI: what was said there stays in its session; the other agents do not see it"),
            Err(e) => format!("cannot open {kind}'s native TUI: {e}"),
        };
        let w = self.w();
        self.info(wrap_line(&note, w, dim()));
    }
}
