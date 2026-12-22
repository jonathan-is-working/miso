use super::*;

/// What one agent pass needs: the routed configuration, the finished prompt and how it runs.
/// How a pass's process ended (`Chat::end_job`).
pub(super) struct Ended {
    pub entry: usize,
    pub kind: AgentKind,
    pub state: State,
    pub took: Duration,
    pub failure: Option<crate::fusion::failure::Failure>,
    /// A guarded pass: the snapshot from before it and its calls.
    pub guarded: Option<(String, Vec<(String, serde_json::Value)>)>,
    /// Its calls (a fan-out's end check reads them).
    pub tools: Vec<(String, serde_json::Value)>,
}

pub(super) struct PassSpec {
    /// The reply the pass writes into.
    pub entry: usize,
    pub decision: Decision,
    pub prompt: String,
    pub images: Vec<PathBuf>,
    /// Runs read-only whatever `/permissions` says (`/review`, `/ask`).
    pub read_only: bool,
    /// The permission level this pass runs with.
    pub permissions: String,
    /// Native session to resume (None: a fresh one, as for a side question).
    pub resume: Option<String>,
    /// Exchanges of the conversation handed over as an excerpt (shown in the reply).
    pub handed: usize,
    /// A side pass: fresh session (`resume` must be None), never the holder, never resumed,
    /// kept out of the conversation handed to other agents.
    pub aside: bool,
    /// Verified read-only (a review): the snapshot of the tree from before the pass (taken by
    /// the caller, off the UI thread); the tree is checked against it when the pass ends and
    /// what the reviewer's write tools named is put back.
    pub guard: Option<String>,
}

impl Chat {
    pub(super) fn on_msg(&mut self, m: Msg, env: &Env) {
        match m {
            Msg::Approval(r) => {
                if !matches!(self.phase, Phase::Running(_)) {
                    r.deny("no turn is running in miso", false);
                } else if approve::covered(&self.allow_rules, &r.tool, &r.input) {
                    r.allow();
                } else {
                    if self.approvals.is_empty() {
                        self.approval_sel = 0;
                        // the terminal's bell: the turn waits for the user
                        let _ = write!(std::io::stdout(), "\x07");
                        let _ = std::io::stdout().flush();
                        if env.cfg.chat.notify {
                            notify::send(&format!("{} is waiting for your approval", self.agent_running()));
                        } else if self.focused == Some(false) {
                            extras::notify("miso", &format!("{} is waiting for your approval", self.agent_running()));
                        }
                    }
                    self.approvals.push_back(r);
                }
            }
            Msg::EndSnap(entry, before, end) => {
                // only for the turn it was taken for (the conversation may have been cleared)
                if let Some(rep) = self.reply_mut(entry).filter(|r| r.snap.as_deref() == Some(before.as_str())) {
                    if end.is_some() {
                        rep.end_slot = None;
                    }
                    rep.snap_end = end;
                    self.persist(env);
                    // an /undo was waiting for this snapshot
                    if let Some(w) = self.undo_wait.clone() {
                        match w.on_end_snap(entry, &before, self.busy()) {
                            WaitVerdict::Keep => {}
                            WaitVerdict::Run => {
                                self.undo_wait = None;
                                self.undo(env, w.all);
                            }
                            WaitVerdict::Cancel => self.cancel_undo_wait("a turn started meanwhile"),
                        }
                    }
                }
            }
            Msg::Routed(gen, r, snap) => {
                let Phase::Routing { gen: g, entry } = self.phase else { return };
                if g != gen {
                    return;
                }
                self.phase = Phase::Idle;
                // a turn that never started has nothing for /undo to put back: no snapshot, or
                // /undo would stop at it (no end snapshot) instead of reaching the earlier turns
                if let (Some(rep), true) = (self.reply_mut(entry), r.is_ok()) {
                    rep.snap = snap;
                }
                if let Some((_, why)) = self.failover_notice.take().filter(|(g, _)| *g == gen) {
                    let line = match &r {
                        Ok((d, _)) => format!("  ↻ {why}: retrying on {}", d.profile.label()),
                        Err(e) => format!("  ✗ {why}: {e}"),
                    };
                    self.emit(vec![Line::styled(line, Style::default().fg(th::warn()))]);
                }
                match r {
                    Err(e) => {
                        if let Some(rep) = self.reply_mut(entry) {
                            rep.error = Some(format!("routing failed: {e}"));
                            rep.end(State::Failed);
                        }
                        self.sync(entry);
                        self.persist(env);
                    }
                    Ok((d, notes)) => {
                        if let Some(rep) = self.reply_mut(entry) {
                            rep.decision = Some(d);
                            rep.notes = notes;
                        }
                        self.start(entry, env);
                    }
                }
                self.sync(entry);
            }
            Msg::PassReady(gen, entry, guard, snap) => {
                if !matches!(self.phase, Phase::Guard { gen: g, .. } if g == gen) {
                    return;
                }
                self.phase = Phase::Idle;
                let Some((_, mut spec)) = self.prepared.take().filter(|(g, s)| *g == gen && s.entry == entry) else { return };
                let stopped = self.chain.is_none();
                let mut failed = None;
                match guard {
                    Some(Ok(before)) => spec.guard = Some(before),
                    Some(Err(e)) => {
                        failed = Some(format!("review not started: cannot snapshot the files to check it stays read-only ({e})"))
                    }
                    None => {}
                }
                if stopped {
                    failed = Some("stopped before it started".to_string());
                }
                if let Some(rep) = self.reply_mut(entry) {
                    // only a pass that starts has a snapshot to be undone to
                    if failed.is_none() {
                        rep.snap = snap;
                    }
                    if let Some(why) = &failed {
                        rep.error = Some(why.clone());
                        rep.end(if stopped { State::Interrupted } else { State::Failed });
                    }
                }
                if failed.is_none() {
                    self.launch_pass(spec, env);
                    // the CLI could not even be spawned: nothing ran, nothing to undo
                    if !matches!(self.phase, Phase::Running(_)) {
                        if let Some(rep) = self.reply_mut(entry) {
                            rep.snap = None;
                        }
                    }
                }
                self.sync(entry);
                // a pass that did not start has ended: the chain moves on
                if !matches!(self.phase, Phase::Running(_)) {
                    self.pass_ended(entry, env);
                }
            }
            Msg::FanReady(gen, entries, guard) => {
                if !matches!(self.phase, Phase::Guard { gen: g } if g == gen) {
                    return;
                }
                self.phase = Phase::Idle;
                let Some((_, specs)) = self.prepared_fan.take().filter(|(g, _)| *g == gen) else { return };
                self.start_fan(entries, specs, guard, env);
            }
            Msg::FanEnd(pass, end) => {
                let settled = match &mut self.phase {
                    Phase::Fan(f) => {
                        f.book.set_end(pass, end);
                        f.book.settled()
                    }
                    _ => false,
                };
                if settled {
                    self.fan_complete(env);
                }
            }
            Msg::FanGuarded(gen, entries, before, r) => {
                if !matches!(self.phase, Phase::Guard { gen: g } if g == gen) {
                    return;
                }
                self.phase = Phase::Idle;
                self.fan_checked(entries, Some((before, r)), env);
            }
            Msg::FusionPlanned(gen, entry, r) => {
                if !matches!(self.phase, Phase::Guard { gen: g } if g == gen) {
                    return;
                }
                self.phase = Phase::Idle;
                // Esc while the turn was being read: no review
                if self.fusion_wait.take() != Some((gen, entry)) {
                    return;
                }
                self.fusion_planned(entry, *r, env);
            }
            Msg::Restored(gen, entry, r) => {
                if !matches!(self.phase, Phase::Guard { gen: g } if g == gen) {
                    return;
                }
                self.phase = Phase::Idle;
                self.fusion_restored(entry, r, env);
            }
            Msg::Guarded(gen, entry, before, r) => {
                if !matches!(self.phase, Phase::Guard { gen: g, .. } if g == gen) {
                    return;
                }
                self.phase = Phase::Idle;
                self.guard_done(entry, before, r, env);
            }
            Msg::Failover(gen, entry, changed) => {
                if !matches!(self.phase, Phase::Routing { gen: g, .. } if g == gen) {
                    return;
                }
                self.phase = Phase::Idle;
                self.failover_decided(entry, changed, env);
            }
            Msg::Copied(n) => {
                // only while nothing more important is shown
                if self.flash.as_ref().is_none_or(|f| !f.1) {
                    self.flash = Some((format!("copied to the clipboard · {n} character{}", if n == 1 { "" } else { "s" }), false));
                }
            }
            Msg::Compacted(gen, kind, r) => {
                if !matches!(self.phase, Phase::Info { gen: g, .. } if g == gen) {
                    return;
                }
                self.phase = Phase::Idle;
                match r {
                    Ok(new_id) => {
                        if let Some(s) = self.sessions[kind as usize].as_mut() {
                            if let Some(id) = new_id {
                                s.id = id;
                            }
                            s.ctx = (None, s.ctx.1);
                        }
                        self.persist(env);
                        self.info(vec![Line::styled(
                            format!("  {}'s session compacted: its next turn starts from a summary", companion::short(kind)),
                            Style::default().fg(th::ok()),
                        )]);
                        if let Some(to) = self.after_compact.take() {
                            self.apply_switch(env, to);
                        }
                    }
                    Err(e) => {
                        let not = if self.after_compact.take().is_some() { " · model unchanged" } else { "" };
                        self.info(vec![Line::styled(
                            format!("  /compact failed: {}{not}", adapters::short(&e, 200)),
                            Style::default().fg(th::due()),
                        )]);
                    }
                }
            }
            Msg::Info(gen, lines) => {
                if matches!(self.phase, Phase::Info { gen: g, .. } if g == gen) {
                    self.phase = Phase::Idle;
                    self.info(lines);
                }
            }
            Msg::Out(gen, line) => {
                if let Phase::Shell(j) = &mut self.phase {
                    if j.gen == gen {
                        j.output.push_str(&line);
                        j.output.push('\n');
                    }
                    return;
                }
                // a fan-out's critics are told apart by their pass id: they do not stream into the scrollback
                let fan = matches!(self.phase, Phase::Fan(_));
                let routed = match &self.phase {
                    Phase::Fan(f) => f.book.entry_of(gen),
                    _ => None,
                };
                let Some(job) = self.job_mut(gen) else { return };
                job.last_event = Instant::now();
                job.stall_warned = false;
                let events = if job.app { codex_app::parse_line(&line) } else { adapters::for_agent(job.kind).parse_line(&line) };
                let entry = routed.unwrap_or(job.entry);
                let mut session = None;
                for ev in &events {
                    match ev {
                        AgentEvent::RateLimits(w) => {
                            job.limits = w.clone();
                            crate::limits::invalidate();
                        }
                        AgentEvent::Result { ok, detail, .. } => job.result = Some((*ok, detail.clone())),
                        AgentEvent::Session(id) => session = Some(id.clone()),
                        _ => {}
                    }
                }
                let root = format!("{}/", self.cwd(env).display());
                if let Some(rep) = self.reply_mut(entry) {
                    if rep.session.is_none() {
                        rep.session = session;
                    }
                    for ev in events {
                        let ev = match ev {
                            AgentEvent::Tool(t) => AgentEvent::Tool(t.replace(&root, "")),
                            AgentEvent::ToolCall { id, title, input } => {
                                AgentEvent::ToolCall { id, title: title.replace(&root, ""), input }
                            }
                            AgentEvent::ToolResult { id, ok, output } => {
                                AgentEvent::ToolResult { id, ok, output: output.replace(&root, "") }
                            }
                            other => other,
                        };
                        apply(rep, ev);
                    }
                }
                if !fan {
                    self.sync(entry);
                }
            }
            Msg::Err(gen, line) => {
                if let Phase::Shell(j) = &mut self.phase {
                    if j.gen == gen {
                        j.output.push_str(&line);
                        j.output.push('\n');
                    }
                    return;
                }
                if line.trim().is_empty() {
                    return;
                }
                if let Some(job) = self.job_mut(gen) {
                    job.last_event = Instant::now();
                    job.stall_warned = false;
                    job.stderr.push_back(line);
                    if job.stderr.len() > 20 {
                        job.stderr.pop_front();
                    }
                }
            }
            Msg::Eof(gen) => {
                if let Phase::Shell(j) = &mut self.phase {
                    if j.gen == gen {
                        j.open_streams = j.open_streams.saturating_sub(1);
                    }
                    return;
                }
                if let Some(job) = self.job_mut(gen) {
                    job.open_streams = job.open_streams.saturating_sub(1);
                }
            }
        }
    }

    /// The process a stream message with this pass id belongs to: the running pass, or one of
    /// the critics of a fan-out.
    fn job_mut(&mut self, gen: u64) -> Option<&mut Job> {
        match &mut self.phase {
            Phase::Running(j) if j.gen == gen => Some(j),
            Phase::Fan(f) => f.jobs.iter_mut().find(|j| j.gen == gen),
            _ => None,
        }
    }

    /// Launch the routed agent for `entry` (headless, native session resumed).
    pub(super) fn start(&mut self, entry: usize, env: &Env) {
        let Some(Entry::Turn { user, skill, reply }) = self.entries.get(entry) else { return };
        let Some(d) = reply.decision.clone() else { return };
        let (aside, images) = (reply.aside, reply.images.clone());
        let permissions = if reply.read_only { "read".to_string() } else { self.permissions.clone() };
        let kind = d.profile.agent;
        // a side question starts a fresh session (its answer stays out of the agent's own)
        let sess = if aside {
            None
        } else {
            self.sessions[kind as usize].as_ref().filter(|s| s.profile.acp == d.profile.acp).map(|s| (s.id.clone(), s.seen, s.ctx))
        };
        let from = sess.as_ref().map_or(0, |s| s.1).min(entry);
        let (user, skill) = (user.clone(), skill.clone());
        let read_only = reply.read_only;
        let ctx_now = sess.as_ref().map(|s| s.2);
        let had_session = sess.is_some();
        // the task state written by the agents: handed first to an agent taking over
        let state_path = (env.cfg.chat.state_file && !aside).then(|| self.state_path(env));
        let state = state_path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| truncate_chars(t.trim(), STATE_MAX))
            .filter(|t| !t.is_empty());
        // sized to the room left in this agent's window; the state carries the gist
        let mut budget = context_budget(env.cfg.chat.context_chars, ctx_now);
        if state.is_some() {
            budget /= 2;
        }
        let (excerpt, handed) = handoff(&self.entries[from..entry], budget);
        let takes_over = handed > 0 || !had_session;
        let files = if handed > 0 { changed_since(&self.cwd(env), &self.entries[from..entry]) } else { vec![] };
        let (excerpt, handed) = handover(state.as_deref().filter(|_| takes_over), &files, &excerpt, handed);
        let mut prompt = build_prompt(&user, skill.as_ref(), kind, &excerpt, handed, had_session);
        if !had_session && !aside {
            // first message of this agent in the conversation: its session keeps the rules
            let dir = ensure_work_dir(&self.cwd(env), &env.cfg.chat.work_dir);
            prompt = with_note(&prompt, &work_dir_note(&dir), skill.is_some());
            if let Some(p) = state_path.as_ref().filter(|_| !read_only) {
                prompt = with_note(&prompt, &state_rule(p), skill.is_some());
            }
        } else if let Some(p) = state_path.as_ref().filter(|_| !read_only) {
            // a one-line reminder (the rule itself may have been compacted away)
            prompt = with_note(
                &prompt,
                &format!("[Miso] If this turn changes the task state, rewrite {} (same sections, at most 40 lines).", p.display()),
                skill.is_some(),
            );
        }
        if self.undo_note {
            prompt = with_note(
                &prompt,
                "[Miso] The user reverted the file changes of the previous turn(s) with /undo: the files are back as they were before them. Check the files before relying on what was done.",
                skill.is_some(),
            );
        }
        // the agents look outside the project only when they know they may
        if !self.add_dirs.is_empty() && !aside && (self.dirs_untold[kind as usize] || !had_session) {
            prompt = with_note(&prompt, &dirs_note(&self.add_dirs), skill.is_some());
            self.dirs_untold[kind as usize] = false;
        }
        self.undo_note = false;
        let spec =
            PassSpec { entry, decision: d, prompt, images, read_only, permissions, resume: sess.map(|s| s.0), handed, aside, guard: None };
        self.launch_pass(spec, env);
    }

    /// Launch one agent pass for `spec.entry` (headless): the part of `start` that does not
    /// depend on the conversation, reusable for any pass (main, review, aside).
    pub(super) fn launch_pass(&mut self, spec: PassSpec, env: &Env) {
        let gen = self.gen;
        if let Some(job) = self.spawn_pass(spec, env, gen) {
            self.phase = Phase::Running(Box::new(job));
        }
    }

    /// Start the process of a pass; its stream messages carry `gen` (the pass id). None when it
    /// could not start (the entry is then over, failed).
    pub(super) fn spawn_pass(&mut self, spec: PassSpec, env: &Env, gen: u64) -> Option<Job> {
        let PassSpec { entry, decision: d, prompt, images, read_only, permissions, resume, handed, aside, guard } = spec;
        debug_assert!(!aside || resume.is_none(), "an aside pass never resumes a session");
        let mut prompt = prompt;
        let kind = d.profile.agent;
        // images: codex and claude get the pictures, the others their paths
        let caps = adapters::for_profile(&env.cfg, &d.profile).capabilities();
        let acp = kind == AgentKind::Acp;
        let pictures = !images.is_empty() && caps.images;
        if !images.is_empty() && !pictures {
            let list: Vec<String> = images.iter().map(|p| p.display().to_string()).collect();
            prompt = format!("{prompt}\n\nAttached images (read these files): {}", list.join(", "));
        }
        let mut profile = d.profile.clone();
        // codex through app-server: sandbox and approvals are set on its thread (codex_app)
        let app = caps.app_server && env.cfg.chat.codex_app_server;
        if !app {
            profile.extra_args.extend(adapters::headless_permission_args(kind, &permissions));
            if !self.perm_warned[kind as usize] {
                if let Some(w) = adapters::profile_permission_warning(&env.cfg, &d.profile, &permissions) {
                    self.perm_warned[kind as usize] = true;
                    self.info(vec![Line::styled(format!("  ⚠ {w}"), Style::default().fg(th::warn()))]);
                }
            }
        }
        // more working directories
        if !self.add_dirs.is_empty() {
            match kind {
                AgentKind::Claude | AgentKind::Antigravity => {
                    for d in &self.add_dirs {
                        profile.extra_args.extend(["--add-dir".to_string(), d.display().to_string()]);
                    }
                }
                // ACP: the session starts in the project folder
                AgentKind::Acp => {}
                AgentKind::Codex => {
                    let roots: Vec<String> = self.add_dirs.iter().map(|d| format!("{:?}", d.display().to_string())).collect();
                    profile.extra_args.extend(["-c".to_string(), format!("sandbox_workspace_write.writable_roots=[{}]", roots.join(","))]);
                }
            }
        }
        if kind == AgentKind::Codex && env.cfg.chat.network && !read_only {
            profile.extra_args.extend(["-c".to_string(), "sandbox_workspace_write.network_access=true".to_string()]);
        }
        // Claude's permission prompts come to miso (approval panel) instead of being denied
        let asked = ((caps.live_approvals && !caps.app_server && (self.approve_sock.is_some() || acp)) || app)
            && !matches!(permissions.as_str(), "read" | "all" | adapters::REVIEW);
        if asked && !acp {
            if let Some(sock) = &self.approve_sock {
                profile.extra_args.extend(approve::claude_args(sock));
            }
        }
        if kind == AgentKind::Claude {
            // streamed text (verified: deltas, then the whole message again)
            profile.extra_args.push("--include-partial-messages".into());
        }
        // claude takes images in a stream-json message on stdin
        let stdin_text = if pictures && kind == AgentKind::Claude {
            profile.extra_args.extend(["--input-format".to_string(), "stream-json".to_string()]);
            claude_message(&prompt, &images)
        } else {
            prompt.clone()
        };
        let work_cwd = self.cwd(env);
        let exe = env.cfg.exe_for(&d.profile);
        let adapter = adapters::for_profile(&env.cfg, &d.profile);
        let launch = adapters::Launch { exe: &exe, profile: &profile, prompt: &prompt, resume: resume.as_deref() };
        let mut cmd = adapter.command(&launch);
        if asked && !acp {
            // the user may take a while to answer
            cmd.env("MCP_TOOL_TIMEOUT", "86400000");
        }
        cmd.current_dir(&work_cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(if adapter.prompt_on_stdin() { Stdio::piped() } else { Stdio::null() })
            // own process group: Échap / Ctrl-C stop the agent and its tools, never miso
            .process_group(0);

        let meta = {
            let main = self.entries.get(entry).and_then(|e| match e {
                Entry::Turn { user, reply, .. } if reply.role.is_none() && !reply.aside => Some(user.as_str()),
                _ => None,
            });
            let (pattern, chain_id) = match self.entries.get(entry) {
                Some(Entry::Turn { reply, .. }) => (reply.pattern.clone(), reply.chain_id.clone()),
                _ => (None, None),
            };
            TaskMeta {
                tier: self.tier.to_string(),
                pattern: pattern.or_else(|| Some("single".into())),
                kind: main.map(|u| crate::fusion::signals::signals(u, 0).kind.to_string()),
                chain_id,
            }
        };
        let task_id = record_start(env, &d, resume.clone(), &meta);
        if let Some(rep) = self.reply_mut(entry) {
            rep.task_id = task_id.clone();
        }
        let mut ctl = None;
        let mut acp_ctl = None;
        let spawned = if acp {
            let (tx, tx2, tx3) = (self.tx.clone(), self.tx.clone(), self.tx.clone());
            // an ACP review pass runs in the agent's `read` mode
            let permissions = if permissions == adapters::REVIEW { "read".to_string() } else { permissions.clone() };
            let level_mode = adapters::acp_level_mode(&env.cfg, &d.profile, &permissions);
            crate::acp_client::spawn(
                cmd,
                crate::acp_client::Params {
                    name: d.profile.acp.clone().unwrap_or_default(),
                    cwd: work_cwd.clone(),
                    prompt: prompt.clone(),
                    images: if pictures { images } else { vec![] },
                    model: profile.model.clone(),
                    mode: profile.mode.clone(),
                    level_mode,
                    resume: resume.clone(),
                    permissions,
                },
                crate::acp_client::Hooks {
                    out: Box::new(move |l| {
                        let _ = tx.send(Msg::Out(gen, l));
                    }),
                    approve: Some(Box::new(move |tool, input, reply| {
                        let _ = tx2.send(Msg::Approval(approve::Request { tool, input, reply, asker: approve::Asker::Codex }));
                    })),
                    eof: Box::new(move || {
                        let _ = tx3.send(Msg::Eof(gen));
                    }),
                },
            )
            .map(|(child, c)| {
                acp_ctl = Some(c);
                child
            })
        } else if app {
            codex_app::spawn(
                codex_app::Launch {
                    exe: &exe,
                    cwd: &work_cwd,
                    prompt: prompt.clone(),
                    model: profile.model.clone(),
                    effort: profile.effort.clone(),
                    resume: resume.clone(),
                    config: codex_app::config_pairs(&profile.extra_args),
                    permissions: &permissions,
                    images: if pictures { images } else { vec![] },
                },
                gen,
                self.tx.clone(),
            )
            .map(|(child, c)| {
                ctl = Some(c);
                child
            })
        } else {
            cmd.spawn()
        };
        let rep = self.reply_mut(entry).expect("turn");
        rep.handed = handed;
        rep.aside = aside;
        rep.asked = asked;
        rep.session = resume;
        rep.started = Instant::now();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                let msg = if e.kind() == std::io::ErrorKind::NotFound {
                    format!("CLI not found: \"{exe}\" (see [cli] in the configuration)")
                } else {
                    format!("cannot start \"{exe}\": {e}")
                };
                rep.error = Some(msg.clone());
                rep.end(State::Failed);
                if let Some(id) = task_id {
                    record_end(&id, kind, Status::Failed, sessions::now(), 0, None, rep, &[], Some(msg));
                }
                return None;
            }
        };
        rep.state = State::Running;
        if let Some(mut stdin) = child.stdin.take() {
            std::thread::spawn(move || {
                let _ = stdin.write_all(stdin_text.as_bytes());
            });
        }
        // app-server: its driver reads stdout and ends with Eof
        let mut open = u8::from(app || acp);
        if let Some(out) = child.stdout.take() {
            pipe(out, gen, self.tx.clone(), false);
            open += 1;
        }
        if let Some(err) = child.stderr.take() {
            pipe(err, gen, self.tx.clone(), true);
            open += 1;
        }
        Some(Job {
            gen,
            entry,
            kind,
            child,
            task_id,
            started_at: sessions::now(),
            stderr: VecDeque::new(),
            result: None,
            limits: vec![],
            open_streams: open,
            exit: None,
            interrupt: None,
            declined: false,
            app,
            ctl,
            acp_ctl,
            last_event: Instant::now(),
            stall_warned: false,
            guard,
        })
    }

    /// Stall warning: the agent has been silent for a long time. Only tells the user (once per
    /// silence, in the conversation and, when the window is not focused, by notification); the
    /// agent keeps running and `Esc` stays the way to stop it. True when a warning was added.
    pub(super) fn watchdog(&mut self) -> bool {
        let (entry, kind, idle) = match &self.phase {
            Phase::Running(j) if j.exit.is_none() && j.interrupt.is_none() && !j.stall_warned => (j.entry, j.kind, j.last_event.elapsed()),
            _ => return false,
        };
        // waiting for the user's answer is not a stall of the agent
        if idle < STALL_IDLE || !self.approvals.is_empty() {
            return false;
        }
        let in_tool = self.reply_mut(entry).is_some_and(|r| matches!(r.parts.last(), Some(Part::Tool(t)) if t.result.is_none()));
        if !stall_due(idle, in_tool) {
            return false;
        }
        if let Phase::Running(j) = &mut self.phase {
            j.stall_warned = true;
        }
        let name = companion::short(kind);
        let msg = format!(
            "no output from {name} for {}{} — it may be thinking or stuck; it keeps running (Esc stops it)",
            secs(idle),
            if in_tool { " while a tool call runs" } else { "" }
        );
        if let Some(rep) = self.reply_mut(entry) {
            rep.streaming = false;
            rep.parts.push(Part::Warn(msg));
        }
        self.sync(entry);
        if self.focused == Some(false) {
            extras::notify("miso", &format!("{name} has been silent for {}", secs(idle)));
        }
        true
    }

    /// Process supervision; true when something changed.
    pub(super) fn poll_jobs(&mut self, env: &Env) -> bool {
        let stalled = self.watchdog();
        let polled = self.poll_jobs_inner(env);
        stalled || polled
    }

    pub(super) fn poll_jobs_inner(&mut self, env: &Env) -> bool {
        match &mut self.phase {
            Phase::Running(job) => {
                let mut changed = false;
                if job.exit.is_none() {
                    if let Ok(Some(st)) = job.child.try_wait() {
                        job.exit = Some((st, Instant::now()));
                        changed = true;
                    }
                }
                if job.exit.is_none() && job.interrupt.is_some_and(|t| t.elapsed() > GRACE) {
                    signal_group(&job.child, libc::SIGKILL);
                }
                // a grandchild may keep the pipes open after the CLI exited
                if job.exit.is_some_and(|(_, at)| job.open_streams == 0 || at.elapsed() > Duration::from_secs(2)) {
                    self.finish(env);
                    return true;
                }
                changed
            }
            Phase::Fan(_) => self.poll_fan(env),
            Phase::Shell(j) => {
                if j.exit.is_none() {
                    if let Ok(Some(st)) = j.child.try_wait() {
                        j.exit = Some((st, Instant::now()));
                    }
                }
                if !j.exit.is_some_and(|(_, at)| j.open_streams == 0 || at.elapsed() > Duration::from_secs(1)) {
                    return false;
                }
                let Phase::Shell(j) = std::mem::replace(&mut self.phase, Phase::Idle) else { return false };
                let code = j.exit.and_then(|(s, _)| s.code());
                let w = self.w();
                let mut lines: Vec<Line<'static>> = vec![];
                let all: Vec<&str> = j.output.lines().collect();
                let skip = all.len().saturating_sub(60);
                if skip > 0 {
                    lines.push(Line::styled(format!("  … {skip} line(s) above"), dim()));
                }
                for l in &all[skip..] {
                    lines.extend(prefixed(l, "  ", w, dim()));
                }
                lines.push(match (code, j.interrupted) {
                    (_, true) => Line::styled("  ■ interrupted".to_string(), Style::default().fg(th::warn())),
                    (Some(0), _) => Line::styled(format!("  ✓ {}", secs(j.started.elapsed())), dim()),
                    (c, _) => Line::styled(
                        format!("  ✗ code {}", c.map(|c| c.to_string()).unwrap_or("signal".into())),
                        Style::default().fg(th::due()),
                    ),
                });
                self.emit(lines);
                self.entries.push(Entry::Shell { cmd: j.cmd.clone(), output: j.output.clone(), code });
                self.persist(env);
                true
            }
            _ => false,
        }
    }

    pub(super) fn finish(&mut self, env: &Env) {
        self.branch = git_branch(&self.cwd(env));
        for r in self.approvals.drain(..) {
            r.deny("the turn ended before the user answered", false);
        }
        let Phase::Running(job) = std::mem::replace(&mut self.phase, Phase::Idle) else { return };
        let Some(ended) = self.end_job(*job, false, env) else { return };
        let Ended { entry, kind, state, took, failure, guarded, .. } = ended;
        let work_cwd = self.cwd(env);
        // a pass of a review (or a turn one follows) is told once, at the end of the review
        let in_review = self.chain.is_some();
        if let Some(f) = failure {
            self.failover_check(entry, f, env);
        }
        match guarded {
            // the check runs off the UI thread; the next pass waits for it
            Some((before, tools)) => {
                self.gen += 1;
                let gen = self.gen;
                self.phase = Phase::Guard { gen };
                let (cwd, tx) = (work_cwd.clone(), self.tx.clone());
                std::thread::spawn(move || {
                    let r = super::review::guard_check(&cwd, &before, &tools);
                    let _ = tx.send(Msg::Guarded(gen, entry, before, r));
                });
            }
            // the next pass of a multi-pass command (/review), when one is queued
            None => match self.fusion_candidate(entry) {
                // a fusion tier reads what the turn wrote, off the UI thread, and may review it
                Some(job) => self.start_fusion_plan(entry, job, env),
                None => self.pass_ended(entry, env),
            },
        }
        // tell the user, when they are elsewhere
        let ended = match state {
            State::Done => "finished",
            State::Interrupted => "stopped",
            _ => "failed",
        };
        let reviewed = in_review || matches!(self.phase, Phase::Guard { .. });
        if env.cfg.chat.notify {
            if !reviewed && state != State::Interrupted && notify::worth_telling(took, 1) {
                notify::send(&format!("{} {ended} ({})", companion::short(kind), secs(took)));
            }
        } else if state != State::Interrupted && (self.focused == Some(false) || (self.focused.is_none() && took > Duration::from_secs(30)))
        {
            extras::notify("miso", &format!("{} {ended} ({})", companion::short(kind), secs(took)));
        }
    }

    /// The process of a pass is over: its entry ends, the run is recorded, the agent's health and
    /// session are updated. `fan`: one of several critics (nothing is written to the scrollback
    /// yet and its calls are kept for the single end check).
    pub(super) fn end_job(&mut self, job: Job, fan: bool, env: &Env) -> Option<Ended> {
        let st = job.exit.map(|(s, _)| s);
        let code = st.and_then(|s| s.code());
        let stderr_hint = {
            let tail: Vec<_> = job.stderr.iter().rev().take(3).rev().cloned().collect();
            if tail.is_empty() {
                String::new()
            } else {
                format!(" — stderr: {}", adapters::short(&tail.join(" | "), 300))
            }
        };
        let (state, error) = if job.declined {
            (State::Interrupted, Some(format!("stopped: you declined an action. Tell {} what to do instead.", companion::short(job.kind))))
        } else if job.interrupt.is_some() {
            (State::Interrupted, Some("interrupted by the user".to_string()))
        } else if !st.is_some_and(|s| s.success()) {
            let e = match &job.result {
                Some((false, Some(d))) => format!("{d}{stderr_hint}"),
                _ => format!("the CLI exited with {}{stderr_hint}", code.map(|c| format!("code {c}")).unwrap_or("a signal".into())),
            };
            (State::Failed, Some(e))
        } else {
            match &job.result {
                Some((false, d)) => (State::Failed, Some(d.clone().unwrap_or("the agent reported an error".into()))),
                _ => (State::Done, None),
            }
        };
        // health: a success clears the agent's cooldown, a failure opens the one its kind calls for
        let failure = (state == State::Failed).then(|| {
            let ev = crate::fusion::failure::EventsSummary {
                result_detail: job.result.as_ref().and_then(|(ok, d)| if *ok { None } else { d.clone() }),
                limits: job.limits.clone(),
                timed_out: false,
            };
            let tail = job.stderr.iter().cloned().collect::<Vec<_>>().join("\n");
            crate::fusion::failure::classify_failure(job.kind, code, &tail, &ev)
        });
        match (&failure, state) {
            (Some(f), _) => crate::fusion::health::note_outcome(job.kind, Some(f)),
            (None, State::Done) => crate::fusion::health::note_outcome(job.kind, None),
            _ => {}
        }
        let entry = job.entry;
        let kind = job.kind;
        let tx = self.tx.clone();
        let work_cwd = self.cwd(env);
        let rep = self.reply_mut(entry)?;
        // a review pass is checked for writes once the CLI has exited (see `Msg::Guarded`): the
        // calls it made, kept to know which files it named
        let tools: Vec<(String, serde_json::Value)> = if job.guard.is_some() || fan {
            // a call the stream says failed (a denied write) wrote nothing: it names no file
            rep.parts
                .iter()
                .filter_map(|p| match p {
                    Part::Tool(t) if !matches!(t.result, Some((false, _))) => Some((t.title.clone(), t.input.clone())),
                    _ => None,
                })
                .collect()
        } else {
            vec![]
        };
        let guarded = job.guard.clone().map(|before| (before, tools.clone()));
        rep.error = error.clone();
        rep.stderr = job.stderr.iter().rev().take(4).rev().cloned().collect();
        rep.streaming = false;
        rep.end(state);
        let session = rep.session.clone();
        let profile = rep.decision.as_ref().map(|d| d.profile.clone());
        if let Some(before) = rep.snap.clone() {
            // the end-of-turn snapshot is taken off the UI thread; `/undo` waits on the slot
            rep.end_slot = Some(snapshot::spawn_end(work_cwd.clone(), move |end| {
                let _ = tx.send(Msg::EndSnap(entry, before, end));
            }));
        }
        if let Some(id) = &job.task_id {
            let status = match state {
                State::Done => Status::Finished,
                State::Interrupted => Status::Interrupted,
                _ => Status::Failed,
            };
            let dur = rep.elapsed.unwrap_or_default().as_millis() as u64;
            record_end(id, kind, status, job.started_at, dur, code, rep, &job.limits, error);
        }
        let (aside, ctx, took) = (rep.aside, rep.context, rep.elapsed.unwrap_or_default());
        if let (Some(id), Some(profile), false) = (session, profile, aside) {
            let ctx = if ctx.0.is_some() { ctx } else { self.sessions[kind as usize].as_ref().map_or((None, None), |s| s.ctx) };
            if let Some(w) = ctx.1 {
                extras::learn_window(kind, profile.model.as_deref(), w);
            }
            self.sessions[kind as usize] = Some(AgentSession { id, profile, seen: entry + 1, ctx });
        }
        // a critic of a fan-out is shown whole once they are all over
        if !fan {
            self.sync(entry);
        }
        self.persist(env);
        Some(Ended { entry, kind, state, took, failure, guarded, tools })
    }

    pub(super) fn cancel(&mut self) {
        // stopping also holds the queued messages: they come back to the input box
        if !self.queue.is_empty() && self.input.is_empty() {
            let back: Vec<String> = self.queue.drain(..).collect();
            self.set_input(&back.join("\n"));
        }
        // the failover check is not a routing of the failed turn: stopping it leaves the failure
        // as it was, with /retry on offer
        if let (Some((entry, _)), Phase::Routing { .. }) = (&self.pending_failure, &self.phase) {
            let entry = *entry;
            self.pending_failure = None;
            self.phase = Phase::Idle;
            self.offer_retry(entry, "stopped before miso looked at the files; nothing was retried");
            return;
        }
        match &mut self.phase {
            Phase::Idle => {}
            Phase::Info { .. } => self.phase = Phase::Idle,
            // snapshots or an end check in progress: they finish (data must not be left half
            // reverted), but nothing follows them
            Phase::Guard { .. } if self.fusion_wait.is_some() => {
                // the turn is being read for a review: stop waiting; the worker's late answer is
                // dropped (its generation no longer matches the phase)
                self.fusion_wait = None;
                self.phase = Phase::Idle;
                self.info(vec![Line::styled("  ◆ review skipped: stopped while the change was being read", dim())]);
            }
            Phase::Guard { .. } => {
                self.fusion_wait = None;
                if self.chain.take().is_some() {
                    self.info(vec![Line::styled("  ■ review stopped: the remaining passes were dropped", Style::default().fg(th::warn()))]);
                }
            }
            Phase::Routing { entry, .. } => {
                let entry = *entry;
                self.phase = Phase::Idle;
                if let Some(rep) = self.reply_mut(entry) {
                    rep.error = Some("routing cancelled".into());
                    rep.end(State::Interrupted);
                }
                self.sync(entry);
            }
            Phase::Running(job) => {
                for r in self.approvals.drain(..) {
                    r.deny("the user stopped the turn", true);
                }
                if job.interrupt.is_none() {
                    job.interrupt = Some(Instant::now());
                    // codex stops its turn cleanly when asked; the others get SIGINT
                    if !(job.ctl.as_ref().is_some_and(|c| c.interrupt()) || job.acp_ctl.as_ref().is_some_and(|c| c.interrupt())) {
                        signal_group(&job.child, libc::SIGINT);
                    }
                }
            }
            Phase::Fan(_) => self.fan_interrupt(),
            Phase::Shell(j) => {
                j.interrupted = true;
                signal_group(&j.child, libc::SIGINT);
            }
        }
    }

    /// Before quitting: give the end snapshots still being taken up to 2 s, store them and save,
    /// so that a resumed conversation can `/undo` precisely.
    fn settle_end_snaps(&mut self, env: &Env) {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut stored = false;
        for e in self.entries.iter_mut() {
            let Entry::Turn { reply, .. } = e else { continue };
            let Some(slot) = reply.end_slot.clone().filter(|_| reply.snap_end.is_none()) else { continue };
            if let Some(Some(end)) = slot.wait(deadline.saturating_duration_since(Instant::now())) {
                reply.snap_end = Some(end);
                reply.end_slot = None;
                stored = true;
            }
        }
        if stored {
            self.persist(env);
        }
    }

    pub(super) fn shutdown(&mut self, env: &Env) {
        match &mut self.phase {
            Phase::Running(job) => {
                job.interrupt.get_or_insert_with(Instant::now);
                signal_group(&job.child, libc::SIGKILL);
                let st = job.child.wait().ok();
                job.exit = st.map(|s| (s, Instant::now()));
                self.finish(env);
            }
            Phase::Fan(_) => self.fan_kill(env),
            Phase::Shell(j) => {
                signal_group(&j.child, libc::SIGKILL);
                let _ = j.child.wait();
            }
            _ => {}
        }
        self.settle_end_snaps(env);
        self.record_quit_note();
    }
}

pub(super) fn apply(rep: &mut Reply, ev: AgentEvent) {
    match ev {
        AgentEvent::Model(m) => rep.model = Some(m),
        AgentEvent::Text(t) => {
            // claude sends the whole message after its deltas: it replaces them
            if rep.streaming {
                if let Some(Part::Text(last)) = rep.parts.last_mut() {
                    *last = t;
                    rep.streaming = false;
                    return;
                }
            }
            rep.parts.push(Part::Text(t));
        }
        AgentEvent::TextDelta(d) => {
            match rep.parts.last_mut() {
                Some(Part::Text(t)) if rep.streaming => t.push_str(&d),
                _ => rep.parts.push(Part::Text(d)),
            }
            rep.streaming = true;
        }
        AgentEvent::Tool(t) => {
            rep.streaming = false;
            rep.parts.push(Part::Tool(Tool::plain(&t)));
        }
        AgentEvent::ToolCall { id, title, input } => {
            rep.streaming = false;
            // a retry of a call that never finished (codex: blocked by the sandbox, then run
            // again once approved) takes its place instead of a second line
            let retry = rep.parts.iter_mut().rev().find_map(|p| match p {
                Part::Tool(t) if t.pending() && t.title == title => Some(t),
                _ => None,
            });
            match retry {
                Some(t) => {
                    t.id = Some(id);
                    t.input = input;
                }
                None => rep.parts.push(Part::Tool(Tool { id: Some(id), title, result: None, input, diff: vec![] })),
            }
        }
        AgentEvent::ToolResult { id, ok, output } => {
            let found = rep.parts.iter_mut().rev().find_map(|p| match p {
                Part::Tool(t) if t.id.as_deref() == Some(id.as_str()) => Some(t),
                _ => None,
            });
            if let Some(t) = found {
                if ok {
                    t.diff = match t.name() {
                        // codex gives its diff as the result and its files as `paths`
                        "Edit" | "MultiEdit" | "Write" if !t.input.is_null() && !t.input["paths"].is_array() => {
                            diff::from_claude(t.name(), &t.input)
                        }
                        _ if output.starts_with("@@") || output.contains("\n@@") => diff::from_unified(&output),
                        _ => vec![],
                    };
                }
                t.result = Some((ok, output));
            }
        }
        AgentEvent::Denials(n) => {
            // with approvals in miso, a denial is the user's own answer: nothing to add
            if !rep.asked {
                rep.streaming = false;
                rep.parts.push(Part::Blocked(format!("{n} permission request(s) denied: nobody can approve them in headless mode")));
            }
        }
        AgentEvent::Warning(w) => {
            rep.streaming = false;
            rep.parts.push(Part::Warn(w));
        }
        AgentEvent::Blocked(b) => {
            rep.streaming = false;
            rep.parts.push(Part::Blocked(b));
        }
        AgentEvent::Usage { input_tokens, output_tokens, cost_usd } => {
            let add = |a: Option<u64>, b: Option<u64>| match (a, b) {
                (None, None) => None,
                (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
            };
            rep.usage.input_tokens = add(rep.usage.input_tokens, input_tokens);
            rep.usage.output_tokens = add(rep.usage.output_tokens, output_tokens);
            if let Some(c) = cost_usd {
                rep.usage.cost_usd = Some(rep.usage.cost_usd.unwrap_or(0.0) + c);
            }
        }
        AgentEvent::Result { final_text, .. } => {
            // the final text repeats the streamed message: only used when nothing was shown
            if let Some(t) = final_text.filter(|t| !t.trim().is_empty()) {
                if !rep.parts.iter().any(|p| matches!(p, Part::Text(_))) {
                    rep.parts.push(Part::Text(t));
                }
            }
        }
        AgentEvent::Plan(p) => rep.plan = p,
        AgentEvent::Context { used, window } => {
            if used.is_some() {
                rep.context.0 = used;
            }
            if window.is_some() {
                rep.context.1 = window;
            }
        }
        AgentEvent::Session(_) | AgentEvent::RateLimits(_) => {}
    }
}

pub(super) fn pipe(r: impl std::io::Read + Send + 'static, gen: u64, tx: Sender<Msg>, err: bool) {
    std::thread::spawn(move || {
        let mut rd = BufReader::new(r);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match rd.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let l = String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r']).to_string();
                    if tx.send(if err { Msg::Err(gen, l) } else { Msg::Out(gen, l) }).is_err() {
                        break;
                    }
                }
            }
        }
        let _ = tx.send(Msg::Eof(gen));
    });
}

pub(super) fn signal_group(child: &Child, sig: libc::c_int) {
    let pid = child.id() as libc::pid_t;
    // SAFETY: plain kill(2) on the process group created for this child.
    unsafe {
        libc::kill(-pid, sig);
    }
}

/// What the learning records keep about a pass, beyond the routing decision.
pub(super) struct TaskMeta {
    pub tier: String,
    pub pattern: Option<String>,
    pub kind: Option<String>,
    pub chain_id: Option<String>,
}

pub(super) fn record_start(env: &Env, d: &Decision, resume: Option<String>, meta: &TaskMeta) -> Option<String> {
    let mut store = Store::open(&sessions::default_dir()).ok()?;
    let rec = DecisionRecord {
        source: d.source.clone(),
        reason: d.reason.clone(),
        selector_usage: d.selector_usage.clone(),
        selector_called: d.selector_called,
    };
    let id = store.create_task(&env.project, d.profile.clone(), rec);
    if let Some(t) = store.task_mut(&id) {
        t.status = Status::Running;
        t.native_session_id = resume;
        t.tier = Some(meta.tier.clone());
        t.pattern = meta.pattern.clone();
        t.kind = meta.kind.clone();
        t.chain_id = meta.chain_id.clone();
        t.class_rule = d.class_rule.clone();
    }
    store.save().ok()?;
    Some(id)
}

/// Set what a reviewer concluded on the last run of its task.
pub(super) fn mark_verdict(task_id: Option<&str>, parsed: &crate::fusion::verdict::Parsed) {
    let Some(id) = task_id else { return };
    let (verdict, issues) = match parsed {
        crate::fusion::verdict::Parsed::Ok(v) => (v.verdict.to_string(), Some(v.issues.len() as u32)),
        crate::fusion::verdict::Parsed::Unknown(_) => ("unknown".to_string(), None),
    };
    Store::annotate(&sessions::default_dir(), id, |t| {
        if let Some(r) = t.runs.last_mut() {
            r.verdict = Some(verdict);
            r.issues = issues;
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_end(
    task_id: &str,
    kind: AgentKind,
    status: Status,
    started_at: u64,
    duration_ms: u64,
    exit_code: Option<i32>,
    rep: &Reply,
    limits: &[LimitWindow],
    error: Option<String>,
) {
    let Ok(mut store) = Store::open(&sessions::default_dir()) else { return };
    if let Some(t) = store.task_mut(task_id) {
        t.status = status;
        t.updated_at = sessions::now();
        if rep.session.is_some() {
            t.native_session_id = rep.session.clone();
        }
        let text = rep.text();
        t.runs.push(RunRecord {
            kind: "chat".into(),
            started_at,
            duration_ms,
            status,
            exit_code,
            usage: rep.usage.clone(),
            summary: (!text.is_empty()).then(|| adapters::short(&text, 300)),
            blockers: rep.parts.iter().filter_map(|p| if let Part::Blocked(b) = p { Some(b.clone()) } else { None }).collect(),
            error,
            model: rep.model.clone(),
            role: Some(rep.role.unwrap_or(crate::fusion::Role::Main).to_string()),
            verdict: None,
            issues: None,
            wrote_during_review: false,
        });
    }
    store.record_limits(&kind.to_string(), limits);
    let _ = store.save();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_warning_waits_longer_during_a_tool_call() {
        let secs = Duration::from_secs;
        assert!(!stall_due(secs(299), false));
        assert!(stall_due(secs(300), false));
        assert!(!stall_due(secs(600), true));
        assert!(stall_due(secs(900), true));
    }

    #[test]
    fn deltas_then_full_message_do_not_duplicate() {
        let mut r = Reply::new();
        apply(&mut r, AgentEvent::TextDelta("Hel".into()));
        apply(&mut r, AgentEvent::TextDelta("lo".into()));
        apply(&mut r, AgentEvent::Text("Hello".into()));
        apply(&mut r, AgentEvent::Tool("Bash ls".into()));
        apply(&mut r, AgentEvent::TextDelta("End".into()));
        apply(&mut r, AgentEvent::Text("End.".into()));
        assert_eq!(r.parts, [Part::Text("Hello".into()), Part::Tool(Tool::plain("Bash ls")), Part::Text("End.".into())]);
        // a result attaches to its call
        let mut r = Reply::new();
        apply(&mut r, AgentEvent::ToolCall { id: "a".into(), title: "Bash ls".into(), input: serde_json::Value::Null });
        apply(&mut r, AgentEvent::ToolCall { id: "b".into(), title: "Bash pwd".into(), input: serde_json::Value::Null });
        apply(&mut r, AgentEvent::ToolResult { id: "a".into(), ok: false, output: "nope".into() });
        assert!(matches!(&r.parts[0], Part::Tool(t) if t.result == Some((false, "nope".into()))));
        assert!(matches!(&r.parts[1], Part::Tool(t) if t.pending()));
        // agy: deltas only, final text not repeated
        let mut r = Reply::new();
        apply(&mut r, AgentEvent::TextDelta("OK".into()));
        apply(&mut r, AgentEvent::Result { ok: true, detail: None, final_text: Some("OK".into()) });
        assert_eq!(r.parts, [Part::Text("OK".into())]);
    }
}
