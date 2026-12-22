use super::*;

impl Chat {
    /// Switch the routing mode; a fusion tier is remembered for `/eco` to return to.
    pub(super) fn set_tier(&mut self, t: crate::fusion::Tier) {
        self.tier = t;
        if !t.is_eco() {
            self.fusion_tier = t;
        }
    }

    pub(super) fn tier_text(&self) -> String {
        if self.tier.is_eco() {
            "eco (quota-saving, one pass)".into()
        } else {
            format!("{} (tier {})", self.tier.label(), self.tier)
        }
    }

    pub(super) fn submit(&mut self, env: &Env) -> Act {
        let a = self.submit_inner(env);
        // only for the message this submit sent (a command may send nothing)
        self.display_once = None;
        a
    }

    pub(super) fn submit_inner(&mut self, env: &Env) -> Act {
        let text = self.input_str().trim().to_string();
        if text.is_empty() {
            return Act::None;
        }
        if self.busy() {
            // codex takes it into the running turn (as in Codex); otherwise it is queued
            if !text.starts_with(['/', '!', '$']) && self.steer(&extras::expand_pastes(&text)) {
                self.set_input("");
                self.vim.reset();
                self.popup = None;
                return Act::None;
            }
            self.enqueue();
            return Act::None;
        }
        self.popup = None;
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
            extras::save_history(&env.project, &text);
        }
        self.hist_pos = None;
        self.set_input("");
        self.vim.reset();
        // large pastes: the history keeps the markers, the agent gets the text
        let typed = text;
        let text = extras::expand_pastes(&typed);
        self.display_once = (text != typed).then_some(typed);

        if let Some(cmd) = text.strip_prefix('!') {
            self.run_shell(cmd.trim(), env);
            return Act::None;
        }
        if let Some(rest) = text.strip_prefix('/') {
            let (name, arg) = rest.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim())).unwrap_or((rest, ""));
            if complete::command(name).is_some() {
                return self.command(name, arg, env);
            }
            if let Some(s) = self.skills.iter().find(|s| s.name == name).cloned() {
                self.send(env, arg.to_string(), Some(s));
                return Act::None;
            }
            if let Some(c) = self.commands.iter().find(|c| c.name == name).cloned() {
                self.send(env, c.expand(arg), None);
                return Act::None;
            }
            self.info(vec![Line::styled(format!("  unknown command: /{name} — /help for the list"), Style::default().fg(th::due()))]);
            return Act::None;
        }
        if let Some(rest) = text.strip_prefix('$') {
            let (name, arg) = rest.split_once(char::is_whitespace).map(|(a, b)| (a, b.trim())).unwrap_or((rest, ""));
            if let Some(s) = self.skills.iter().find(|s| s.name == name).cloned() {
                self.send(env, arg.to_string(), Some(s));
                return Act::None;
            }
        }
        self.send(env, text, None);
        Act::None
    }

    pub(super) fn send(&mut self, env: &Env, msg: String, skill: Option<Skill>) {
        self.cancel_undo_wait("a new message was sent");
        let once = self.oneshot.take().unwrap_or_default();
        let images = std::mem::take(&mut self.images);
        let shown = match &skill {
            Some(s) => format!("${} {msg}", s.name).trim_end().to_string(),
            None => msg.clone(),
        };
        let mut cfg = env.cfg.clone();
        if let Some(s) = &skill {
            if let Some(a) = self.forced_agent(env) {
                if !s.agents.contains(&a) {
                    self.info(vec![Line::styled(
                        format!("  skill {} only exists for {}: change profile (/model)", s.name, agents_text(&s.agents)),
                        Style::default().fg(th::due()),
                    )]);
                    return;
                }
            }
            restrict(&mut cfg, &s.agents);
        }
        // only claude and codex read images
        let mut only = once.agents.clone();
        if !images.is_empty() {
            only = if only.is_empty() {
                vec![AgentKind::Claude, AgentKind::Codex]
            } else {
                only.into_iter().filter(|a| *a != AgentKind::Antigravity).collect()
            };
        }
        if !only.is_empty() && cfg.profiles.iter().any(|p| p.enabled && only.contains(&p.agent)) {
            restrict(&mut cfg, &only);
        }
        let fusion_tier = !self.tier.is_eco();
        // eco: the selector reads the routing context inside the request text, as always;
        // fusion: the exchanges travel separately, so the signals are read from the message alone
        let mut request = if fusion_tier { shown.clone() } else { routing_request(&self.entries, &shown) };
        if let Some(s) = &skill {
            request.push_str(&format!("\n(skill \"{}\": {})", s.name, s.description));
        }
        if !once.hint.is_empty() {
            request.push_str(&format!("\n({})", once.hint));
        }
        let mut manual = self.manual(env);
        // a forced agent that this message excludes (/review by another agent, images): route
        if !only.is_empty() && self.forced_agent(env).is_some_and(|a| !only.contains(&a)) {
            manual = ManualChoice { profile: None, agent: None, model: None, effort: None };
        }
        // stay on the agent holding the conversation (unless this message is routed elsewhere)
        let cont = skill.is_none() && images.is_empty() && is_continuation(&msg);
        let prefer = if manual.is_set() || !once.agents.is_empty() || once.aside {
            None
        } else if let Some((agent, model)) = self.lock.clone() {
            let keep = self.holder().filter(|(_, p, ok)| *ok && cont && p.agent == agent && p.model == model).map(|h| h.1);
            Some(crate::Prefer { agent, keep, min_left: 0.0, lock: Some(model) })
        } else if !env.cfg.chat.sticky {
            None
        } else {
            self.holder().map(|(agent, last, ok)| crate::Prefer {
                agent,
                keep: (ok && cont).then_some(last),
                min_left: env.cfg.chat.sticky_min_pct / 100.0,
                lock: None,
            })
        };
        let w = self.w();
        let display = self.display_once.take();
        let mut lines = render_user(display.as_deref().unwrap_or(&shown), w);
        for p in &images {
            lines.push(Line::styled(format!("  ▣ {}", p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()), dim()));
        }
        self.emit(lines);
        let mut reply = Reply::new();
        reply.images = images;
        reply.aside = once.aside;
        reply.display = display;
        reply.read_only = once.read_only || self.permissions == "read";
        let snap = !reply.read_only;
        self.entries.push(Entry::Turn { user: msg, skill, reply });
        let entry = self.entries.len() - 1;
        self.gen += 1;
        let gen = self.gen;
        let (cwd, tx, tier) = (self.cwd(env), self.tx.clone(), self.tier);
        let mut input = crate::fusion::Input::default();
        let mut prev_snap = None;
        if fusion_tier {
            input.learned = self.learned_now(env);
            // the entry just pushed is this message: the exchanges are the ones before it
            let before = &self.entries[..self.entries.len() - 1];
            input.exchanges = routing_exchanges(before);
            input.handoff_chars = Some(handoff(before, env.cfg.chat.context_chars).0.chars().count());
            input.holder_ctx = self.holder().and_then(|(a, ..)| self.sessions[a as usize].as_ref()).map_or((None, None), |s| s.ctx);
            prev_snap = before.iter().rev().find_map(|e| match e {
                Entry::Turn { reply, .. } if !reply.aside => Some(reply.snap.clone()),
                _ => None,
            });
        }
        self.route_ctx = Some(RouteCtx {
            entry,
            cfg: cfg.clone(),
            request: request.clone(),
            manual: manual.clone(),
            prefer: prefer.clone(),
            tier,
            input: input.clone(),
            forced: manual.is_set() || self.lock.is_some(),
            retried: false,
            failed: vec![],
        });
        self.retry_offer = None;
        std::thread::spawn(move || {
            // the snapshot for /undo is taken while the selector thinks
            let snap = if snap { snapshot::take(&cwd).ok() } else { None };
            if let Some(Some(s)) = &prev_snap {
                input.changed_files = snapshot::changed(&cwd, s).map_or(0, |c| c.len());
            }
            let r = crate::decide_with(&cfg, &cwd, &request, &manual, false, prefer.as_ref(), tier, &input);
            let _ = tx.send(Msg::Routed(gen, r, snap));
        });
        self.phase = Phase::Routing { gen, entry };
    }

    pub(super) fn run_shell(&mut self, cmd: &str, env: &Env) {
        if cmd.is_empty() {
            return;
        }
        self.emit(vec![
            Line::raw(""),
            Line::from(vec![
                Span::styled("! ", Style::default().fg(th::tone()).add_modifier(Modifier::BOLD)),
                Span::styled(cmd.to_string(), bold()),
            ]),
        ]);
        let spawned = std::process::Command::new("sh")
            .args(["-c", cmd])
            .current_dir(self.cwd(env))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(e) => {
                self.emit(vec![Line::styled(format!("  ✗ {e}"), Style::default().fg(th::due()))]);
                return;
            }
        };
        self.gen += 1;
        let gen = self.gen;
        let mut open = 0;
        if let Some(o) = child.stdout.take() {
            pipe(o, gen, self.tx.clone(), false);
            open += 1;
        }
        if let Some(e) = child.stderr.take() {
            pipe(e, gen, self.tx.clone(), true);
            open += 1;
        }
        self.phase = Phase::Shell(Box::new(ShellJob {
            gen,
            cmd: cmd.to_string(),
            child,
            output: String::new(),
            open_streams: open,
            exit: None,
            started: Instant::now(),
            interrupted: false,
        }));
    }

    pub(super) fn command(&mut self, name: &str, arg: &str, env: &Env) -> Act {
        let w = self.w();
        match name {
            "exit" | "quit" => return Act::Quit,
            "native" => return Act::Native,
            "dashboard" => return Act::Dashboard,
            "help" => {
                let key = |k: &str, h: &str, kw: usize| {
                    Line::from(vec![Span::styled(format!("  {k:<kw$}"), Style::default().fg(th::accent())), Span::styled(format!(" {h}"), dim())])
                };
                let mut l = vec![Line::styled("  Commands", bold())];
                for c in complete::COMMANDS {
                    l.push(key(format!("/{} {}", c.name, c.args).trim_end(), c.help, 32));
                }
                l.push(Line::raw(""));
                l.push(Line::styled("  Prefixes", bold()));
                for (p, h) in [
                    ("/skill", "claude or agy skill (offered with the commands)"),
                    ("$skill", "skill (codex style): routing is limited to the agents that have it"),
                    ("@path", "mention a file or directory of the project (fuzzy completion)"),
                    ("!command", "run a shell command; its output is handed to the agents"),
                    ("\\ + Enter", "new line (also Alt-Enter, Ctrl-J)"),
                ] {
                    l.push(key(p, h, 32));
                }
                l.push(Line::raw(""));
                l.push(Line::styled(format!("  Vim keys ({}, /vim on|off)", if self.vim_on { "on" } else { "off" }), bold()));
                for (p, h) in [
                    ("Esc · i a I A o O", "Normal mode · back to Insert (before/after, line start/end, new line)"),
                    ("h l 0 ^ $ w b e W B E", "move by character, line start / first non-blank / end, word, WORD"),
                    ("f F t T ; ,  gg G  j k", "find on the line and repeat · buffer start / end · lines (history at the edges)"),
                    ("d c y + motion, dd cc yy", "delete / change / yank (iw aw objects, counts: 3w, d2w)"),
                    ("x X D C s S r ~ J p P", "edit, replace, toggle case, join, put"),
                    ("u Ctrl-r . : Enter", "undo / redo · repeat the last change · start a /command · send"),
                ] {
                    l.push(key(p, h, 32));
                }
                l.push(Line::raw(""));
                l.push(Line::styled("  Keys", bold()));
                for (p, h) in [
                    ("Tab", "complete; while an agent works: queue the message"),
                    ("Shift-Tab · Alt-M", "mode: edits → auto → plan (read-only) · cycle forced profiles (like /model)"),
                    ("Ctrl-F", "routing tier: standard → high → max → eco (same as /tier, /eco)"),
                    ("Ctrl-T", "review passes (judge, critics): one line each / in full, from the next one on"),
                    ("↑ / ↓ · Ctrl-R", "message history (kept across runs) · search it"),
                    ("Enter while codex works", "add the message to its running turn (other agents: queued)"),
                    ("Ctrl-V · drop a file", "attach an image (claude, codex)"),
                    ("Esc / Ctrl-C", "stop the current reply; Ctrl-C on an empty line: quit"),
                    ("Ctrl-O", "open the current agent session in its native TUI"),
                    ("Ctrl-D · Ctrl-Q", "dashboard · quit"),
                ] {
                    l.push(key(p, h, 32));
                }
                self.info(l);
            }
            "agent" => self.open_agent_picker(env),
            "worktree" => self.worktree_cmd(env, arg),
            "model" => {
                if arg.is_empty() {
                    // the model menu, as in Claude Code's /model
                    let cur = match (&self.triplet, self.profile, &self.lock) {
                        _ if self.acp.is_some() => self.acp.as_ref().map(|(n, m)| modelpick::Current { agent: AgentKind::Acp, acp: Some(n.clone()), model: m.clone(), effort: None }),
                        (Some((a, m, e)), _, _) => Some(modelpick::Current { agent: *a, acp: None, model: Some(m.clone()), effort: e.clone() }),
                        (None, Some(i), _) => {
                            let p = &env.cfg.profiles[i];
                            Some(modelpick::Current { agent: p.agent, acp: p.acp.clone(), model: p.model.clone(), effort: p.effort.clone() })
                        }
                        (None, None, Some((a, m))) => Some(modelpick::Current { agent: *a, acp: None, model: m.clone(), effort: None }),
                        _ => None,
                    };
                    match self.catalog_with_acp(env) {
                        Some(cat) => self.model_pick = Some(modelpick::build(&cat, &env.cfg.profiles, cur.as_ref())),
                        None => {
                            self.set_input("/model ");
                            self.flash = Some(("model list still loading: pick from the completion list".into(), false));
                        }
                    }
                } else if arg == "auto" {
                    self.request_switch(env, Switch::Auto);
                } else if let Some(i) = env.cfg.profiles.iter().position(|p| p.id == arg && p.enabled) {
                    self.request_switch(env, Switch::Profile(i));
                } else if let Some(rest) = arg.strip_prefix("acp:") {
                    let (n, m) = match rest.split_once('/') {
                        Some((n, m)) => (n, Some(m.to_string())),
                        None => (rest, None),
                    };
                    if env.cfg.acp_agent(n).is_none() {
                        self.info(vec![Line::styled(format!("  no [[acp]] named {n}"), Style::default().fg(th::due()))]);
                        return Act::None;
                    }
                    self.request_switch(env, Switch::Acp(n.to_string(), m));
                } else if let Some((a, rest)) = arg.split_once('/') {
                    let (m, e) = match rest.rsplit_once('/') {
                        Some((m, e)) => (m.to_string(), Some(e.to_string())),
                        None => (rest.to_string(), None),
                    };
                    let Some(agent) = AgentKind::parse(a) else {
                        self.info(vec![Line::styled(format!("  unknown agent: {a} (claude | codex | agy)"), Style::default().fg(th::due()))]);
                        return Act::None;
                    };
                    let cat = self.catalog();
                    let info = cat.as_ref().and_then(|c| c.find(agent, Some(&m)).cloned());
                    if let (Some(i), Some(e)) = (&info, &e) {
                        if !i.efforts.contains(e) {
                            let ok = if i.efforts.is_empty() { "none (the effort is part of the model id)".to_string() } else { i.efforts.join(" | ") };
                            self.info(vec![Line::styled(format!("  {m} does not accept effort {e}: {ok}"), Style::default().fg(th::due()))]);
                            return Act::None;
                        }
                    }
                    let note = if info.is_none() && cat.is_some() { "  (not in the native model list: passed as is)" } else { "" };
                    self.request_switch(env, Switch::Triplet(agent, m, e, note.to_string()));
                } else {
                    self.info(vec![Line::styled(format!("  unknown profile: {arg} (or use <agent>/<model>[/<effort>])"), Style::default().fg(th::due()))]);
                }
            }
            "lock" => {
                let ok = Style::default().fg(th::ok());
                if arg == "off" {
                    match self.lock.take() {
                        Some((a, m)) => self.info(vec![Line::styled(format!("  unlocked {}: automatic routing again", family_label(a, m.as_deref())), ok)]),
                        None => self.info(vec![Line::styled("  not locked", dim())]),
                    }
                } else if arg.is_empty() {
                    if let Some((a, m)) = &self.lock {
                        self.info(vec![Line::styled(format!("  locked on {} · /lock off to unlock · /lock <agent>/<model> for another", family_label(*a, m.as_deref())), dim())]);
                        return Act::None;
                    }
                    // the model forced, else the one that answered last
                    let fam = match (&self.triplet, self.profile) {
                        (Some((a, m, _)), _) => Some((*a, Some(m.clone()))),
                        (None, Some(i)) => Some((env.cfg.profiles[i].agent, env.cfg.profiles[i].model.clone())),
                        _ => self.holder().map(|(a, p, _)| (a, p.model)),
                    };
                    match fam {
                        Some((a, m)) => self.request_switch(env, Switch::Lock(a, m)),
                        None => self.info(vec![Line::styled("  nothing to lock yet: send a message first, or /lock <agent>/<model>", dim())]),
                    }
                } else if let Some(p) = env.cfg.profiles.iter().find(|p| p.id == arg && p.enabled) {
                    self.request_switch(env, Switch::Lock(p.agent, p.model.clone()));
                } else {
                    let mut it = arg.split('/');
                    let (a, m) = (it.next().unwrap_or(""), it.next().unwrap_or("default"));
                    let Some(agent) = AgentKind::parse(a) else {
                        self.info(vec![Line::styled(format!("  unknown model: {arg} (<agent>/<model>, a profile, or off)"), Style::default().fg(th::due()))]);
                        return Act::None;
                    };
                    // the effort is not part of the lock: the router keeps choosing it
                    let m = (!m.is_empty() && m != "default").then(|| m.to_string());
                    self.request_switch(env, Switch::Lock(agent, m));
                }
            }
            "models" => {
                if arg == "refresh" {
                    let (cat, cfg, tx) = (self.catalog.clone(), env.cfg.clone(), self.tx.clone());
                    self.gen += 1;
                    let gen = self.gen;
                    std::thread::spawn(move || {
                        let c = crate::catalog::load(&cfg, true);
                        let lines = models_lines(&c, w);
                        if let Ok(mut g) = cat.lock() {
                            *g = Some(c);
                        }
                        let _ = tx.send(Msg::Info(gen, lines));
                    });
                    self.phase = Phase::Info { gen, what: "asking each CLI for its models".into(), started: Instant::now() };
                } else {
                    match self.catalog() {
                        Some(c) => self.info(models_lines(&c, w)),
                        None => self.info(vec![Line::styled("  model list still loading — try again in a second", dim())]),
                    }
                }
            }
            "sessions" if arg == "list" || arg == "all" => self.list_sessions(env, arg == "all", w),
            "sessions" => return self.guard_idle(Act::Sessions, "open the sessions"),
            "resume" => {
                if arg.is_empty() {
                    return self.guard_idle(Act::Sessions, "open the sessions");
                }
                self.resume(env, arg);
            }
            "vim" => {
                let on = match arg {
                    "on" => true,
                    "off" => false,
                    "" => !self.vim_on,
                    _ => {
                        self.info(vec![Line::styled(format!("  unknown value: {arg} (on | off)"), Style::default().fg(th::due()))]);
                        return Act::None;
                    }
                };
                self.vim_on = on;
                self.vim.reset();
                crate::dashboard::save_vim_setting(on);
                self.info(vec![Line::styled(
                    if on {
                        "  vim keys on — Esc: Normal mode · i a o: Insert · Enter sends in both · /help for the keys"
                    } else {
                        "  vim keys off — plain line editing"
                    },
                    Style::default().fg(th::ok()),
                )]);
            }
            "companion" | "buddy" => self.companion_cmd(arg),
            "theme" if arg.is_empty() => self.open_theme_picker(),
            "theme" => {
                if arg == "follow" {
                    th::set(th::second_brain().or_else(|| th::by_name("kanso-zen")).unwrap_or(0));
                    crate::dashboard::save_theme_setting("follow");
                } else if let Some(i) = th::by_name(arg) {
                    th::set(i);
                    crate::dashboard::save_theme_setting(arg);
                } else if !arg.is_empty() {
                    self.info(vec![Line::styled(format!("  unknown theme: {arg} (/theme then Tab for the list)"), Style::default().fg(th::due()))]);
                    return Act::None;
                }
                apply_colors();
                let t = th::current();
                self.info(vec![Line::from(vec![
                    Span::styled("  theme ", dim()),
                    Span::styled(t.label, bold()),
                    Span::styled("  ● accent", Style::default().fg(th::accent())),
                    Span::styled("  ● ok", Style::default().fg(th::ok())),
                    Span::styled("  ● warning", Style::default().fg(th::warn())),
                    Span::styled("  ● error", Style::default().fg(th::due())),
                    Span::styled("  (also for miso dash; lines already shown keep the old one)", dim()),
                ])]);
            }
            "permissions" => {
                if matches!(arg, "read" | "edits" | "auto" | "all") {
                    if !self.trusted && arg != "read" {
                        self.info(vec![Line::styled("  this folder is not trusted yet: /trust first", Style::default().fg(th::due()))]);
                        return Act::None;
                    }
                    self.permissions = arg.to_string();
                } else if !arg.is_empty() {
                    self.info(vec![Line::styled(format!("  unknown level: {arg} (read | edits | auto | all)"), Style::default().fg(th::due()))]);
                    return Act::None;
                }
                self.info(wrap_line(&format!("  permissions {}", permissions_text(&self.permissions)), w, dim()));
            }
            "eco" => {
                self.set_tier(self.tier.toggle_eco(self.fusion_tier));
                self.info(wrap_line(&format!("  routing {}", self.tier_text()), w, dim()));
            }
            "tier" | "fusion" => {
                if arg.is_empty() {
                    self.info(wrap_line(&format!("  routing {} · /tier standard | high | max | eco (Ctrl-F cycles)", self.tier_text()), w, dim()));
                } else {
                    match arg.parse::<crate::fusion::Tier>() {
                        Ok(t) => {
                            self.set_tier(t);
                            self.info(wrap_line(&format!("  routing {}", self.tier_text()), w, dim()));
                        }
                        Err(e) => self.info(vec![Line::styled(format!("  {e}"), Style::default().fg(th::due()))]),
                    }
                }
            }
            "new" | "clear" => {
                self.entries.clear();
                self.sessions = [None, None, None, None];
                self.chat_id = None;
                self.created_at = sessions::now();
                self.title = None;
                self.redo.clear();
                self.undo_wait = None;
                (self.route_ctx, self.retry_offer, self.pending_failure) = (None, None, None);
                self.undo_note = false;
                self.note_changes_left();
                self.set_work(env, None);
                self.emit(vec![Line::raw(""), Line::styled(format!("─── new conversation {}", "─".repeat(30)), dim())]);
                self.worktree_start(env);
            }
            "status" => {
                let sel = env
                    .cfg
                    .selector
                    .as_ref()
                    .map(|s| if s.provider == "cli" { s.chain.iter().map(|a| a.label()).collect::<Vec<_>>().join(" → ") } else { s.provider.clone() })
                    .unwrap_or("none".into());
                let mut l = vec![
                    kv("directory", &self.cwd(env).display().to_string()),
                    kv("model", &self.forced_label(env).unwrap_or("auto".into())),
                    kv("permissions", permissions_text(&self.permissions)),
                    kv("routing", &self.tier_text()),
                    kv("selector", &sel),
                    kv("messages", &self.entries.iter().filter(|e| matches!(e, Entry::Turn { .. })).count().to_string()),
                    kv("skills", &self.skills.len().to_string()),
                ];
                for s in self.sessions.iter().flatten() {
                    l.push(kv(&agents_text(&[s.profile.agent]), &format!("session {} · {} · saw {} exchange(s)", s.id, s.profile.id, s.seen)));
                }
                self.info(l);
            }
            "why" => {
                let last = self.entries.iter().rev().find_map(|e| match e {
                    Entry::Turn { reply, .. } => Some(reply),
                    _ => None,
                });
                match last.and_then(|r| r.decision.as_ref().map(|d| (d, r))) {
                    None => self.info(vec![Line::styled("  no routed message yet", dim())]),
                    Some((d, r)) => {
                        let mut l = vec![kv("profile", &format!("{} ({})", d.profile.id, d.profile.label())), kv("origin", &d.source.describe())];
                        l.extend(wrap_line(&format!("  reason       {}", d.reason), w, dim()));
                        for n in &r.notes {
                            l.extend(wrap_line(&format!("  ·            {n}"), w, dim()));
                        }
                        if r.handed > 0 {
                            l.push(kv("context", &format!("{} exchange(s) handed over", r.handed)));
                        }
                        // the review of the last turn that was read for one: pattern, reason, reviewers
                        let fusion = self.entries.iter().rev().find_map(|e| match e {
                            Entry::Turn { reply, .. } => reply.fusion_note.clone(),
                            _ => None,
                        });
                        if let Some(f) = fusion {
                            l.extend(wrap_line(&format!("  review       {f}"), w, dim()));
                        }
                        let passes: Vec<String> = self
                            .entries
                            .iter()
                            .filter_map(|e| match e {
                                Entry::Turn { user, reply, .. } if reply.chain_id.is_some() && (user.starts_with('◇') || user.starts_with('◆')) => {
                                    Some(user.clone())
                                }
                                _ => None,
                            })
                            .collect();
                        if !passes.is_empty() {
                            l.extend(wrap_line(&format!("  passes       {}", adapters::short(&passes.join(" · "), 300)), w, dim()));
                        }
                        self.info(l);
                    }
                }
            }
            "diff" => {
                let git = |args: &[&str]| {
                    std::process::Command::new("git")
                        .args(args)
                        .current_dir(self.cwd(env))
                        .output()
                        .map(|o| String::from_utf8_lossy(if o.status.success() { &o.stdout } else { &o.stderr }).to_string())
                        .unwrap_or_else(|e| e.to_string())
                };
                let st = git(&["status", "--short"]);
                let stat = git(&["diff", "--stat"]);
                let mut l = vec![Line::styled("  git status --short", bold())];
                l.extend(st.lines().take(60).map(|x| Line::styled(format!("  {x}"), dim())));
                if st.trim().is_empty() {
                    l.push(Line::styled("  (no changes)", dim()));
                }
                if !stat.trim().is_empty() {
                    l.push(Line::styled("  git diff --stat", bold()));
                    l.extend(stat.lines().take(60).map(|x| Line::styled(format!("  {x}"), dim())));
                }
                self.info(l);
            }
            "copy" => {
                let last = self.entries.iter().rev().find_map(|e| match e {
                    Entry::Turn { reply, .. } if !reply.text().is_empty() => Some(reply.text()),
                    _ => None,
                });
                match last {
                    Some(t) => {
                        let mut out = std::io::stdout();
                        let _ = write!(out, "\x1b]52;c;{}\x07", base64(t.as_bytes()));
                        let _ = out.flush();
                        self.info(vec![Line::styled(
                            format!("  last reply copied ({} characters), if the terminal supports OSC 52", t.chars().count()),
                            dim(),
                        )]);
                    }
                    None => self.info(vec![Line::styled("  no reply to copy", dim())]),
                }
            }
            "skills" => {
                if self.skills.is_empty() {
                    self.info(vec![Line::styled("  no skill found (.claude/skills, .agents/skills, ~/.codex/skills)", dim())]);
                } else {
                    self.info(skills_lines(&self.skills, w));
                }
            }
            "history" => {
                let l = match Store::open(&sessions::default_dir()) {
                    Ok(store) => store
                        .history(&env.project, 12)
                        .iter()
                        .map(|t| {
                            let s = t.runs.last().and_then(|r| r.summary.as_deref()).map(|s| adapters::short(s, 60)).unwrap_or_default();
                            Line::styled(format!("  {}  {:<11} {:<20} {s}", sessions::fmt_ts(t.created_at), t.status.to_string(), t.profile.id), dim())
                        })
                        .collect(),
                    Err(e) => vec![Line::styled(format!("  {e}"), Style::default().fg(th::due()))],
                };
                self.info(l);
            }
            "plan" => {
                if !self.trusted {
                    self.info(vec![Line::styled("  this folder is not trusted yet: agents only read it (/trust to let them edit)", dim())]);
                    return Act::None;
                }
                self.permissions = if self.permissions == "read" { env.cfg.chat.permissions.clone() } else { "read".into() };
                if self.permissions == "read" && env.cfg.chat.permissions == "read" {
                    self.permissions = "edits".into();
                }
                self.info(vec![Line::styled(
                    if self.permissions == "read" {
                        "  plan mode: agents read and propose, nothing is changed (/plan or Shift-Tab to leave)".to_string()
                    } else {
                        format!("  plan mode off: {}", permissions_text(&self.permissions))
                    },
                    Style::default().fg(th::ok()),
                )]);
            }
            "trust" => self.trust_folder(env),
            "statusline" => self.statusline_cmd(arg),
            "state" => {
                if !env.cfg.chat.state_file {
                    self.info(vec![Line::styled("  the task state file is off ([chat] state_file = false)", dim())]);
                    return Act::None;
                }
                if self.chat_id.is_none() && self.entries.is_empty() {
                    self.info(vec![Line::styled("  no task state yet: the agents write it once the work starts", dim())]);
                    return Act::None;
                }
                let p = self.state_path(env);
                if arg == "clear" {
                    let _ = std::fs::remove_file(&p);
                    self.info(vec![Line::styled("  task state cleared: the agents start a new one", Style::default().fg(th::ok()))]);
                    return Act::None;
                }
                match std::fs::read_to_string(&p) {
                    Ok(t) if !t.trim().is_empty() => {
                        let mut l = vec![Line::from(vec![
                            Span::styled("  Task state", bold()),
                            Span::styled(format!("  {} · {} lines · ~{} tokens · handed first to an agent taking over", tilde(&p), t.lines().count(), t.chars().count() / 4), dim()),
                        ])];
                        l.extend(markdown::render(&t, w, "  ", &self.root));
                        self.info(l);
                    }
                    _ => self.info(vec![Line::styled(format!("  no task state yet ({}): the agents write it when the work changes files or makes decisions", tilde(&p)), dim())]),
                }
            }
            "spinner" => {
                let on = match arg {
                    "on" => true,
                    "off" => false,
                    "" => !self.spinner_on,
                    _ => {
                        self.info(vec![Line::styled(format!("  unknown value: {arg} (on | off)"), Style::default().fg(th::due()))]);
                        return Act::None;
                    }
                };
                self.spinner_on = on;
                crate::dashboard::save_spinner_setting(on);
                self.info(vec![Line::styled(
                    if on { "  Miso's words on: a verb on the working line, one per message" } else { "  Miso's words off: the working line shows only what the agent does" },
                    Style::default().fg(th::ok()),
                )]);
            }
            "tools" => {
                let full = match arg {
                    "full" => true,
                    "compact" => false,
                    "" => !self.tools_full,
                    _ => {
                        self.info(vec![Line::styled(format!("  unknown value: {arg} (compact | full)"), Style::default().fg(th::due()))]);
                        return Act::None;
                    }
                };
                self.tools_full = full;
                crate::dashboard::save_tools_setting(full);
                self.info(vec![Line::styled(
                    if full {
                        "  tools in full: each command, read and search with its output (/tools compact for one line per group)"
                    } else {
                        "  tools compact: reads, searches and commands summed up in one line per group; edits keep their diff"
                    },
                    Style::default().fg(th::ok()),
                )]);
            }
            "retry" => return self.guard_idle_then(env, |c, env| c.retry(env), "retry"),
            "undo" => return self.guard_idle_then(env, |c, env| c.undo(env, arg.trim() == "all"), "undo"),
            "redo" => return self.guard_idle_then(env, Self::redo_last, "redo"),
            "review" => return self.guard_idle_then(env, |c, env| c.review_cmd(arg, env), "review"),
            "ask" => {
                if arg.is_empty() {
                    self.info(vec![Line::styled("  /ask <question> — a quick side question, kept out of the conversation", dim())]);
                    return Act::None;
                }
                self.oneshot = Some(OneShot { agents: vec![], read_only: true, aside: true, hint: "side question: a quick answer, prefer a fast, low-cost profile" });
                self.send(env, arg.to_string(), None);
            }
            "init" => self.send(
                env,
                "Write AGENTS.md at the root of this repository (update it if it exists): the instructions any coding agent needs here — \
what the project is, how to build, test and lint it (exact commands), the layout, the conventions and the pitfalls. Keep it short and factual, from the actual files. \
Then, so that every agent reads the same file: if CLAUDE.md does not exist, create it with the single line `@AGENTS.md`; same for GEMINI.md."
                    .to_string(),
                None,
            ),
            "context" => {
                let mut l = vec![Line::styled("  Context window of each agent's session", bold())];
                let mut any = false;
                for s in self.sessions.iter().flatten() {
                    any = true;
                    let a = agents_text(&[s.profile.agent]);
                    let line = match s.ctx {
                        (Some(u), Some(win)) if win > 0 => {
                            let pct = (u as f64 * 100.0 / win as f64).min(100.0);
                            let bar = 20;
                            let full = ((pct / 100.0) * bar as f64).round() as usize;
                            let color = if pct >= 80.0 { th::due() } else if pct >= 60.0 { th::warn() } else { th::ok() };
                            Line::from(vec![
                                Span::styled(format!("  {a:<8}"), Style::default().fg(th::agent(&a))),
                                Span::styled("█".repeat(full), Style::default().fg(color)),
                                Span::styled("░".repeat(bar - full), Style::default().fg(th::faint())),
                                Span::styled(format!(" {pct:>3.0}%  {} / {} tokens · {}", tokens(u), tokens(win), s.profile.id), dim()),
                            ])
                        }
                        (Some(u), _) => Line::styled(format!("  {a:<8}{} tokens used · window unknown · {}", tokens(u), s.profile.id), dim()),
                        _ => Line::styled(format!("  {a:<8}unknown until its next reply · {}", s.profile.id), dim()),
                    };
                    l.push(line);
                }
                if !any {
                    l.push(Line::styled("  no agent session yet", dim()));
                } else {
                    l.push(Line::styled("  /compact [focus] summarizes the last agent's session (claude, codex)", dim()));
                }
                self.info(l);
            }
            "compact" => return self.guard_idle_then(env, |c, env| c.compact(env, arg), "compact"),
            "add-dir" => {
                if arg.is_empty() {
                    let l = if self.add_dirs.is_empty() {
                        vec![Line::styled("  no extra directory — /add-dir <path>", dim())]
                    } else {
                        self.add_dirs.iter().map(|d| Line::styled(format!("  + {}", d.display()), dim())).collect()
                    };
                    self.info(l);
                    return Act::None;
                }
                let p = expand_home(arg.trim_matches(['\'', '"']), &self.cwd(env));
                match p.canonicalize() {
                    Ok(d) if d.is_dir() => {
                        self.info(vec![Line::styled(format!("  agents may also work in {} (claude, codex and agy, this conversation)", d.display()), Style::default().fg(th::ok()))]);
                        if !self.add_dirs.contains(&d) {
                            self.add_dirs.push(d);
                            // agents with a session are told on their next turn
                            self.dirs_untold = [true; 4];
                        }
                    }
                    _ => self.info(vec![Line::styled(format!("  not a directory: {}", p.display()), Style::default().fg(th::due()))]),
                }
            }
            "rename" => {
                if arg.is_empty() {
                    self.info(vec![Line::styled("  /rename <title>", dim())]);
                    return Act::None;
                }
                self.title = Some(arg.to_string());
                self.persist(env);
                self.info(vec![Line::styled(format!("  conversation renamed: {arg}"), Style::default().fg(th::ok()))]);
            }
            "fork" => {
                if self.entries.is_empty() {
                    self.info(vec![Line::styled("  nothing to fork yet", dim())]);
                    return Act::None;
                }
                let old_state = self.chat_id.is_some().then(|| self.state_path(env));
                let old = self.chat_id.take();
                self.created_at = sessions::now();
                // the agents' native sessions stay with the original: here they get an excerpt
                self.sessions = [None, None, None, None];
                let base = self.title.clone().unwrap_or_else(|| store::load(old.as_deref().unwrap_or("")).map(|c| c.title).unwrap_or_else(|_| "conversation".into()));
                self.title = Some(format!("{} (fork)", adapters::short(&base, 80)));
                self.persist(env);
                // the fork starts from the same task state
                if let Some(o) = old_state.filter(|o| o.is_file()) {
                    let _ = std::fs::copy(&o, self.state_path(env));
                }
                self.info(vec![Line::styled(
                    format!("  forked: you are now in {} — {} stays as it was", self.chat_id.clone().unwrap_or_default(), old.unwrap_or("the original".into())),
                    Style::default().fg(th::ok()),
                )]);
            }
            "export" | "share" => self.export(env, arg),
            "usage" => {
                self.gen += 1;
                let gen = self.gen;
                let (cfg, tx) = (env.cfg.clone(), self.tx.clone());
                std::thread::spawn(move || {
                    let qs = crate::limits::gather(&cfg, &[AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity]);
                    let _ = tx.send(Msg::Info(gen, usage_lines(&cfg, &qs, w)));
                });
                self.phase = Phase::Info { gen, what: "reading quotas (claude /usage, agy /quota, codex journal)".into(), started: Instant::now() };
            }
            _ => {}
        }
        Act::None
    }

    /// Run `f` when no turn is running.
    pub(super) fn guard_idle_then(&mut self, env: &Env, f: impl FnOnce(&mut Self, &Env), what: &str) -> Act {
        if self.busy() {
            self.flash = Some((format!("Wait for the reply to finish (or press Esc) to {what}."), true));
        } else {
            f(self, env);
        }
        Act::None
    }

    /// `/undo`: the files go back to the snapshot taken before the last turn not undone yet.
    pub(super) fn undo(&mut self, env: &Env, all: bool) {
        let warn = Style::default().fg(th::due());
        let last = self.entries.iter().enumerate().rev().find_map(|(i, e)| match e {
            Entry::Turn { reply, .. } if reply.snap.is_some() && !reply.undone && !reply.never_ran() => {
                Some((i, reply.snap.clone().unwrap_or_default(), reply.snap_end.clone(), reply.end_slot.clone(), !reply.snap_v2))
            }
            _ => None,
        });
        let Some((i, snap, snap_end, end_slot, legacy)) = last else {
            let why = if snapshot::root(&self.cwd(env)).is_none() {
                "not a git repository: no snapshots"
            } else {
                "no turn to undo (read-only turns change nothing)"
            };
            self.info(vec![Line::styled(format!("  {why}"), dim())]);
            return;
        };
        // a reviewed turn goes back whole, whichever of its passes this is
        if let Some(cid) = self.entries.get(i).and_then(|e| if let Entry::Turn { reply, .. } = e { reply.chain_id.clone() } else { None }) {
            return self.undo_chain(env, &cid, all);
        }
        // never fall back to the whole-tree restore while the turn's end snapshot is pending, failed
        // or lost: it would revert what the user edited since the reply
        let plan = snapshot::plan_undo(snap_end.as_deref(), end_slot.as_ref(), legacy, all);
        match plan {
            snapshot::UndoPlan::Refuse(why) => return self.info(vec![Line::styled(format!("  /undo: {why}"), warn)]),
            snapshot::UndoPlan::Wait => {
                // no freeze: the undo runs when the snapshot arrives (`Msg::EndSnap`)
                self.undo_wait = Some(UndoWait { entry: i, snap: snap.clone(), all });
                self.flash = Some(("/undo: waiting for the end-of-turn snapshot…".into(), false));
                return;
            }
            _ => {}
        }
        let now = match snapshot::take(&self.cwd(env)) {
            Ok(c) => c,
            Err(e) => return self.info(vec![Line::styled(format!("  /undo: {e}"), warn)]),
        };
        // with the end-of-turn snapshot only the turn's own changes are put back, and what the
        // user edited since is kept; without it (older conversation) the whole tree goes back
        // as it was before the turn
        let done = match &plan {
            snapshot::UndoPlan::Turn(end) => snapshot::restore_turn(&self.cwd(env), &snap, end, all),
            _ => snapshot::restore(&self.cwd(env), &snap).map(|files| snapshot::Undone { files, kept: vec![] }),
        };
        match done.map(|u| (u.files, u.kept)) {
            Ok((files, kept)) => {
                if let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(i) {
                    reply.undone = true;
                }
                self.mark_undone(&[i]);
                // without the tree right after the undo, /redo could not tell later edits apart
                let after = snapshot::take(&self.cwd(env));
                self.undo_note = !files.is_empty();
                let user = match &self.entries[i] {
                    Entry::Turn { user, .. } => adapters::short(user, 50),
                    _ => String::new(),
                };
                let mut l = vec![Line::styled(format!("  ↶ files put back as before \"{user}\""), Style::default().fg(th::ok()))];
                if files.is_empty() {
                    l.push(Line::styled("    (that turn changed no file)", dim()));
                }
                l.extend(files_lines(&files));
                if !kept.is_empty() {
                    l.push(Line::styled(
                        format!(
                            "    kept (edited since the turn ended, /undo all takes them too): {}",
                            adapters::short(&kept.join(", "), 200)
                        ),
                        Style::default().fg(th::due()),
                    ));
                }
                match after {
                    Ok(after) => {
                        self.redo.push((now, after, i));
                        l.push(Line::styled(
                            "    the conversation stays; the next agent is told · /redo cancels · /undo again goes one turn further back",
                            dim(),
                        ));
                    }
                    Err(e) => l.push(Line::styled(
                        format!("    /redo is not available for this undo (snapshot failed: {e}) · /undo again goes one turn further back"),
                        Style::default().fg(th::due()),
                    )),
                }
                self.info(l);
                self.persist(env);
            }
            Err(e) => self.info(vec![Line::styled(format!("  /undo failed: {e}"), warn)]),
        }
    }

    /// `/undo` of a reviewed turn (main pass and the passes that followed): every pass that wrote
    /// is put back, the newest first; what the user edited meanwhile is kept.
    fn undo_chain(&mut self, env: &Env, cid: &str, all: bool) {
        let warn = Style::default().fg(th::due());
        let members: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| match e {
                Entry::Turn { reply, .. }
                    if reply.chain_id.as_deref() == Some(cid) && reply.snap.is_some() && !reply.undone && !reply.never_ran() =>
                {
                    Some(i)
                }
                _ => None,
            })
            .collect();
        let mut passes = vec![];
        for &m in &members {
            let Some(Entry::Turn { reply, .. }) = self.entries.get(m) else { continue };
            let (snap, snap_end, slot, legacy) =
                (reply.snap.clone().unwrap_or_default(), reply.snap_end.clone(), reply.end_slot.clone(), !reply.snap_v2);
            match snapshot::plan_undo(snap_end.as_deref(), slot.as_ref(), legacy, all) {
                snapshot::UndoPlan::Turn(end) => passes.push(super::review::ChainPass { start: snap, end }),
                snapshot::UndoPlan::Wait => {
                    self.undo_wait = Some(UndoWait { entry: m, snap, all });
                    self.flash = Some(("/undo: waiting for the end-of-turn snapshot…".into(), false));
                    return;
                }
                snapshot::UndoPlan::Refuse(why) => return self.info(vec![Line::styled(format!("  /undo: {why}"), warn)]),
                snapshot::UndoPlan::Full => {
                    return self
                        .info(vec![Line::styled("  /undo: a pass of this reviewed turn has no end snapshot; nothing was put back", warn)])
                }
            }
        }
        let now = match snapshot::take(&self.cwd(env)) {
            Ok(c) => c,
            Err(e) => return self.info(vec![Line::styled(format!("  /undo: {e}"), warn)]),
        };
        match super::review::undo_passes(&self.cwd(env), &passes, all) {
            Ok(u) => {
                for e in self.entries.iter_mut() {
                    if let Entry::Turn { reply, .. } = e {
                        if reply.chain_id.as_deref() == Some(cid) {
                            reply.undone = true;
                        }
                    }
                }
                self.mark_undone(&members);
                let after = snapshot::take(&self.cwd(env));
                self.undo_note = !u.files.is_empty();
                let first = members.first().and_then(|m| match &self.entries[*m] {
                    Entry::Turn { user, .. } => Some(adapters::short(user, 50)),
                    _ => None,
                });
                let mut l = vec![Line::styled(
                    format!(
                        "  ↶ files put back as before \"{}\" and the {} review pass(es) after it",
                        first.unwrap_or_default(),
                        members.len().saturating_sub(1)
                    ),
                    Style::default().fg(th::ok()),
                )];
                if u.files.is_empty() {
                    l.push(Line::styled("    (that turn changed no file)", dim()));
                }
                l.extend(files_lines(&u.files));
                if !u.kept.is_empty() {
                    l.push(Line::styled(
                        format!("    kept (edited since, /undo all takes them too): {}", adapters::short(&u.kept.join(", "), 200)),
                        warn,
                    ));
                }
                match (after, members.last()) {
                    (Ok(after), Some(last)) => {
                        self.redo.push((now, after, *last));
                        l.push(Line::styled("    the conversation stays; the next agent is told · /redo cancels", dim()));
                    }
                    _ => l.push(Line::styled("    /redo is not available for this undo", warn)),
                }
                self.info(l);
                self.persist(env);
            }
            Err(e) => self.info(vec![Line::styled(format!("  /undo failed: {e}"), warn)]),
        }
    }

    /// Drop an `/undo` still waiting for an end snapshot, telling the user.
    pub(super) fn cancel_undo_wait(&mut self, why: &str) {
        if self.undo_wait.take().is_some() {
            self.flash = Some((format!("undo cancelled: {why}; run /undo again"), true));
        }
    }

    pub(super) fn redo_last(&mut self, env: &Env) {
        let Some((before_undo, undo_end, i)) = self.redo.pop() else {
            self.info(vec![Line::styled("  nothing to redo", dim())]);
            return;
        };
        // only what the undo changed comes back; files edited since the undo are kept
        match snapshot::redo(&self.cwd(env), &undo_end, &before_undo) {
            Ok(r) => {
                let cid = match self.entries.get(i) {
                    Some(Entry::Turn { reply, .. }) => reply.chain_id.clone(),
                    _ => None,
                };
                for (j, e) in self.entries.iter_mut().enumerate() {
                    if let Entry::Turn { reply, .. } = e {
                        if j == i || (cid.is_some() && reply.chain_id == cid) {
                            reply.undone = false;
                        }
                    }
                }
                let mut l = vec![Line::styled(
                    "  ↷ undo cancelled: the files it put back are as they were before /undo",
                    Style::default().fg(th::ok()),
                )];
                // `D` here is a file the redo removes: shown like an undo's created file
                let shown: Vec<(char, String)> = r.files.iter().map(|(s, p)| (if *s == 'D' { 'A' } else { *s }, p.clone())).collect();
                l.extend(files_lines(&shown));
                if !r.kept.is_empty() {
                    l.push(Line::styled(
                        format!("    kept (edited since the /undo): {}", adapters::short(&r.kept.join(", "), 200)),
                        Style::default().fg(th::due()),
                    ));
                }
                self.info(l);
                self.persist(env);
            }
            Err(e) => self.info(vec![Line::styled(format!("  /redo failed: {e}"), Style::default().fg(th::due()))]),
        }
    }

    /// `/compact`: summarize the last agent's native session (claude: `/compact`, codex:
    /// `thread/compact/start`).
    pub(super) fn compact(&mut self, env: &Env, focus: &str) {
        let last = self.entries.iter().rev().find_map(|e| match e {
            Entry::Turn { reply, .. } if !reply.aside => reply.decision.as_ref().map(|d| d.profile.agent),
            _ => None,
        });
        let Some(s) = last.and_then(|k| self.sessions[k as usize].as_ref()) else {
            self.info(vec![Line::styled("  no agent session to compact yet", dim())]);
            return;
        };
        let (kind, id, profile) = (s.profile.agent, s.id.clone(), s.profile.clone());
        let exe = env.cfg.cli.for_agent(kind).to_string();
        let (cwd, focus) = (self.cwd(env), focus.to_string());
        let codex_cfg = codex_app::config_pairs(&profile.extra_args);
        if !adapters::for_agent(kind).capabilities().compact {
            self.info(vec![Line::styled(format!("  {kind} cannot compact a session in headless mode"), dim())]);
            return;
        }
        self.gen += 1;
        let (gen, tx) = (self.gen, self.tx.clone());
        std::thread::spawn(move || {
            let r: Result<Option<String>, String> = match kind {
                AgentKind::Claude => {
                    let cmd = format!("/compact {focus}").trim_end().to_string();
                    std::process::Command::new(&exe)
                        .args(["-p", &cmd, "--resume", &id, "--output-format", "json"])
                        .current_dir(&cwd)
                        .stdin(Stdio::null())
                        .output()
                        .map_err(|e| e.to_string())
                        .and_then(|o| {
                            let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
                            if o.status.success() && v["is_error"] != true {
                                Ok(v["session_id"].as_str().map(String::from))
                            } else {
                                Err(v["result"]
                                    .as_str()
                                    .map(String::from)
                                    .unwrap_or_else(|| String::from_utf8_lossy(&o.stderr).trim().to_string()))
                            }
                        })
                }
                _ => codex_app::compact(&exe, &cwd, &id, &codex_cfg).map(|_| None),
            };
            let _ = tx.send(Msg::Compacted(gen, kind, r));
        });
        self.phase = Phase::Info { gen, what: format!("compacting {}'s session", companion::short(kind)), started: Instant::now() };
    }

    /// `/export [file]`: the conversation as Markdown.
    pub(super) fn export(&mut self, env: &Env, arg: &str) {
        let turns: Vec<extras::ExportTurn> = self
            .entries
            .iter()
            .map(|e| match e {
                Entry::Turn { user, reply, .. } => extras::ExportTurn {
                    user: user.clone(),
                    agent: reply
                        .decision
                        .as_ref()
                        .map(|d| format!("{} · {}", d.profile.id, reply.model.clone().unwrap_or_else(|| d.profile.label()))),
                    text: reply.text(),
                    tools: reply.parts.iter().filter_map(|p| if let Part::Tool(t) = p { Some(t.title.clone()) } else { None }).collect(),
                },
                Entry::Shell { cmd, output, .. } => extras::ExportTurn {
                    user: format!("!{cmd}"),
                    agent: None,
                    text: format!("```\n{}\n```", output.trim_end()),
                    tools: vec![],
                },
            })
            .collect();
        if turns.is_empty() {
            self.info(vec![Line::styled("  nothing to export yet", dim())]);
            return;
        }
        let title = self.title.clone().unwrap_or_else(|| turns[0].user.lines().next().map(|l| adapters::short(l, 80)).unwrap_or_default());
        let name = if arg.is_empty() {
            format!("sr-{}.md", self.chat_id.clone().unwrap_or_else(|| sessions::now().to_string()))
        } else {
            arg.to_string()
        };
        let path = self.cwd(env).join(name);
        match std::fs::write(&path, extras::markdown(&title, &env.project, &turns)) {
            Ok(()) => self.info(vec![Line::styled(format!("  conversation saved to {}", path.display()), Style::default().fg(th::ok()))]),
            Err(e) => self.info(vec![Line::styled(format!("  cannot write {}: {e}", path.display()), Style::default().fg(th::due()))]),
        }
    }
}
