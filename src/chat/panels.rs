use super::*;

impl Chat {
    /// Open the agent panel: Auto and the installed agents, on the project's last choice.
    pub(super) fn open_agent_picker(&mut self, env: &Env) {
        let last = agentpick::load_last(&env.project);
        let acp: Vec<agentpick::AcpRow> = env
            .cfg
            .acp
            .iter()
            .map(|a| {
                let l = adapters::acp::learned(&a.name);
                let detail = if l.models.is_empty() && l.modes.is_empty() {
                    "models not known yet (miso models)".to_string()
                } else {
                    let n = l.models.len();
                    let modes = if l.modes.is_empty() { String::new() } else { format!(" · modes {}", l.modes.join(", ")) };
                    format!("{n} model{}{modes}", if n == 1 { "" } else { "s" })
                };
                agentpick::AcpRow { name: a.name.clone(), installed: registry::resolve_exe(&a.command[0]).is_some(), detail }
            })
            .collect();
        self.agent_pick = Some(agentpick::build(|a| registry::resolve_exe(env.cfg.cli.for_agent(a)).is_some(), &acp, last));
        let known = self.quotas.lock().map(|g| g.is_some()).unwrap_or(true);
        if !known {
            // remaining quotas arrive later and show on the next redraw
            let (q, cfg) = (self.quotas.clone(), env.cfg.clone());
            std::thread::spawn(move || {
                let qs = crate::limits::gather(&cfg, &[AgentKind::Claude, AgentKind::Codex, AgentKind::Antigravity]);
                if let Ok(mut g) = q.lock() {
                    *g = Some(qs);
                }
            });
        }
    }

    /// Keep the choice as this project's default for the next conversation.
    pub(super) fn remember(&mut self, env: &Env, choice: Option<(AgentKind, Option<String>, Option<String>)>) {
        let last = choice.map(|(a, model, effort)| agentpick::Last { agent: a.to_string(), model, effort, acp: None });
        agentpick::save_last(&env.project, last.as_ref());
    }

    /// Same for an ACP agent, kept with its name.
    pub(super) fn remember_acp(&mut self, env: &Env, name: &str, model: Option<String>) {
        agentpick::save_last(
            &env.project,
            Some(&agentpick::Last { agent: "acp".into(), model, effort: None, acp: Some(name.to_string()) }),
        );
    }

    /// The model catalogue plus one group of rows per installed ACP agent (its default, then the
    /// models it advertised the last time miso asked).
    pub(super) fn catalog_with_acp(&self, env: &Env) -> Option<crate::catalog::Catalog> {
        let mut cat = self.catalog()?;
        for a in env.cfg.acp.iter().filter(|a| registry::resolve_exe(&a.command[0]).is_some()) {
            let info = |id: &str, label: &str, default: bool| crate::catalog::ModelInfo {
                agent: AgentKind::Acp,
                id: id.into(),
                label: label.into(),
                efforts: vec![],
                default_effort: None,
                description: if default { "the agent's own default model".into() } else { String::new() },
                default,
                legacy: false,
                acp: Some(a.name.clone()),
            };
            cat.models.push(info("", "Agent default", true));
            cat.models.extend(adapters::acp::learned(&a.name).models.iter().map(|(id, name)| info(id, name, false)));
        }
        Some(cat)
    }

    pub(super) fn agent_pick_key(&mut self, k: &KeyEvent, env: &Env) {
        let Some(done) = self.agent_pick.as_mut().and_then(|ap| ap.key(k)) else { return };
        let menu = match &done {
            agentpick::Outcome::Models(a) => Some((*a, None)),
            agentpick::Outcome::AcpModels(n) => Some((AgentKind::Acp, Some(n.clone()))),
            _ => None,
        };
        if let Some((a, acp)) = menu {
            let last = self.agent_pick.as_ref().and_then(|ap| ap.last.clone()).filter(|l| l.agent() == Some(a) && l.acp == acp);
            let cur = modelpick::Current {
                agent: a,
                acp,
                model: last.as_ref().and_then(|l| l.model.clone()),
                effort: last.and_then(|l| l.effort),
            };
            match self.catalog_with_acp(env) {
                Some(cat) => {
                    self.agent_pick = None;
                    self.picker_flow = true;
                    self.model_pick = Some(modelpick::build(&cat, &env.cfg.profiles, Some(&cur)));
                }
                None => self.flash = Some(("model list still loading: try again in a moment".into(), false)),
            }
            return;
        }
        self.agent_pick = None;
        match &done {
            agentpick::Outcome::Use(a, m, e) => self.remember(env, Some((*a, Some(m.clone()), e.clone()))),
            agentpick::Outcome::Acp(n, m) => self.remember_acp(env, n, m.clone()),
            _ => self.remember(env, None),
        }
        if let Some(sw) = done.switch() {
            // Auto only needs saying when something was forced or locked before
            if matches!(sw, Switch::Auto) && self.profile.is_none() && self.triplet.is_none() && self.acp.is_none() && self.lock.is_none() {
                return;
            }
            self.lock = None;
            self.request_switch(env, sw);
        }
    }

    /// `miso --agent <agent[/model[/effort]]>`: the same override as `/model`, no panel.
    pub(super) fn start_with(&mut self, env: &Env, spec: &str) {
        let mut parts = spec.splitn(3, '/');
        let agent = parts.next().unwrap_or("");
        let (model, effort) = (parts.next().map(String::from), parts.next().map(String::from));
        let fail = |c: &mut Chat, msg: String| {
            c.flash = Some((msg, true));
            if env.cfg.chat.picker {
                c.open_agent_picker(env);
            }
        };
        if agent == "auto" {
            return;
        }
        if let Some(n) = agent.strip_prefix("acp:") {
            let Some(def) = env.cfg.acp_agent(n) else { return fail(self, format!("--agent {agent}: no [[acp]] named \"{n}\"")) };
            if registry::resolve_exe(&def.command[0]).is_none() {
                return fail(self, format!("--agent {agent}: \"{}\" is not installed", def.command[0]));
            }
            self.remember_acp(env, n, model.clone());
            return self.apply_switch(env, Switch::Acp(n.to_string(), model));
        }
        let Some(a) = AgentKind::parse(agent) else { return fail(self, format!("--agent {agent}: unknown agent (claude | codex | agy)")) };
        if registry::resolve_exe(env.cfg.cli.for_agent(a)).is_none() {
            return fail(self, format!("--agent {agent}: {} is not installed", agents_text(&[a])));
        }
        match model {
            Some(m) => {
                self.remember(env, Some((a, Some(m.clone()), effort.clone())));
                self.apply_switch(env, Switch::Triplet(a, m, effort, String::new()));
            }
            None => {
                // no model given: the reference profile when it belongs to this agent, else the first one
                let enabled = |p: &&Profile| p.enabled && p.agent == a;
                let pick = env
                    .cfg
                    .profiles
                    .iter()
                    .position(|p| p.id == env.cfg.reference && enabled(&p))
                    .or_else(|| env.cfg.profiles.iter().position(|p| enabled(&p)));
                match pick {
                    Some(i) => {
                        self.remember(env, Some((a, env.cfg.profiles[i].model.clone(), env.cfg.profiles[i].effort.clone())));
                        self.apply_switch(env, Switch::Profile(i));
                    }
                    None => fail(self, format!("--agent {agent}: no enabled profile for it; give agent/model[/effort]")),
                }
            }
        }
    }

    pub(super) fn agent_running(&self) -> String {
        match &self.phase {
            Phase::Running(j) => companion::short(j.kind).to_string(),
            _ => "the agent".into(),
        }
    }

    /// Options of the approval panel for the request in front.
    pub(super) fn approval_options(&self) -> Vec<String> {
        let Some(r) = self.approvals.front() else { return vec![] };
        let always = match approve::rule_for(&r.tool, &r.input) {
            (_, Some(p)) => format!("Yes, and don't ask again for `{p}` commands in this conversation"),
            (t, None) => format!("Yes, and don't ask again for {t} in this conversation"),
        };
        vec!["Yes".into(), always, format!("No, and tell {} what to do differently", self.agent_running())]
    }

    /// Keys of the approval panel: ↑↓ choose, Enter confirm, 1 2 3 direct, Esc no. False when
    /// the key is not the panel's (it goes to the input box).
    pub(super) fn approval_key(&mut self, k: &KeyEvent) -> bool {
        let choice = match k.code {
            KeyCode::Up => {
                self.approval_sel = (self.approval_sel + 2) % 3;
                return true;
            }
            KeyCode::Down | KeyCode::Tab => {
                self.approval_sel = (self.approval_sel + 1) % 3;
                return true;
            }
            KeyCode::Enter if self.input.is_empty() => self.approval_sel,
            KeyCode::Char('1') if self.input.is_empty() => 0,
            KeyCode::Char('2') if self.input.is_empty() => 1,
            KeyCode::Char('3') if self.input.is_empty() => 2,
            KeyCode::Esc => 2,
            _ => return false,
        };
        let Some(r) = self.approvals.pop_front() else { return true };
        self.approval_sel = 0;
        match choice {
            0 => r.allow(),
            1 => {
                self.allow_rules.push(approve::rule_for(&r.tool, &r.input));
                r.allow();
                // the other waiting requests it now covers
                let rules = self.allow_rules.clone();
                self.approvals.retain(|x| {
                    let ok = approve::covered(&rules, &x.tool, &x.input);
                    if ok {
                        x.allow();
                    }
                    !ok
                });
            }
            _ => {
                r.deny(
                    "The user said no to this action and wants to tell you what to do instead. Stop here and wait for their message.",
                    true,
                );
                for x in self.approvals.drain(..) {
                    x.deny("The user stopped the turn.", true);
                }
                if let Phase::Running(job) = &mut self.phase {
                    job.declined = true;
                }
            }
        }
        true
    }

    pub(super) fn buddy_label(&self) -> String {
        self.buddy_name.clone().unwrap_or_else(|| self.buddy_kind.label().to_string())
    }

    pub(super) fn companion_cmd(&mut self, arg: &str) {
        let (word, rest) = arg.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((arg, ""));
        let ok = Style::default().fg(th::ok());
        match word {
            "on" | "off" => {
                self.buddy_on = word == "on";
                let who = self.buddy_label();
                let msg = if self.buddy_on {
                    format!("  {who} is back next to the input box")
                } else {
                    format!("  {who} is hiding (/companion on to bring it back)")
                };
                self.info(vec![Line::styled(msg, ok)]);
            }
            "name" if !rest.is_empty() => {
                self.buddy_name = Some(rest.chars().take(14).collect());
                self.buddy_born = Instant::now();
                self.info(vec![Line::styled(format!("  your companion is now called {}", self.buddy_label()), ok)]);
            }
            "name" => {
                self.buddy_name = None;
                self.info(vec![Line::styled(format!("  back to its own name: {}", self.buddy_label()), ok)]);
            }
            "list" => {
                self.companion_gallery();
                return;
            }
            "" | "pet" => {
                self.buddy_on = true;
                self.petted = Some(Instant::now());
                if word.is_empty() {
                    self.info(vec![
                        Line::from(vec![
                            Span::styled(
                                format!("  {}", self.buddy_label()),
                                Style::default().fg(th::accent()).add_modifier(Modifier::BOLD),
                            ),
                            Span::styled(format!(" · {} — {}", self.buddy_kind.name(), self.buddy_kind.blurb()), dim()),
                        ]),
                        Line::styled(
                            "  thinks while routing, works with the agent's colour, cheers or sulks when a reply ends, naps when idle",
                            dim(),
                        ),
                        Line::styled("  /companion list (its moods) · pet · name <name> · off", dim()),
                    ]);
                }
            }
            w => match companion::Kind::parse(w) {
                Some(k) => {
                    self.buddy_kind = k;
                    self.buddy_on = true;
                    self.buddy_born = Instant::now();
                    self.info(vec![Line::styled(format!("  {} joins you — {}", self.buddy_label(), k.blurb()), ok)]);
                }
                None => {
                    self.info(vec![Line::styled(
                        format!("  unknown value: {arg} (list | on | off | pet | name <name>)"),
                        Style::default().fg(th::due()),
                    )]);
                    return;
                }
            },
        }
        crate::dashboard::save_companion_setting(self.buddy_on, self.buddy_kind.name(), self.buddy_name.as_deref());
    }

    /// The companion's moods side by side (`/companion list`).
    pub(super) fn companion_gallery(&mut self) {
        use companion::Mood;
        let col = companion::WIDTH as usize + 2;
        let moods = [
            (Mood::Idle, "idle"),
            (Mood::Routing, "routing"),
            (Mood::Working, "working"),
            (Mood::Happy, "done"),
            (Mood::Sad, "failed"),
            (Mood::Sleepy, "asleep"),
        ];
        let per_row = (self.w().saturating_sub(2) / col).clamp(1, moods.len());
        let mut out = vec![Line::from(vec![
            Span::styled(format!("  {}", self.buddy_label()), Style::default().fg(th::accent()).add_modifier(Modifier::BOLD)),
            Span::styled(format!("  · {}", self.buddy_kind.blurb()), dim()),
        ])];
        for chunk in moods.chunks(per_row) {
            let sprites: Vec<Vec<Line<'static>>> = chunk.iter().map(|(m, label)| companion::sample(self.buddy_kind, *m, label)).collect();
            let h = sprites.iter().map(|s| s.len()).max().unwrap_or(0);
            for y in 0..h {
                let mut spans: Vec<Span<'static>> = vec![Span::raw("  ")];
                for s in &sprites {
                    let line = s.get(y).cloned().unwrap_or_default();
                    let w: usize = line.spans.iter().map(|x| x.content.width()).sum();
                    spans.extend(line.spans);
                    spans.push(Span::raw(" ".repeat(col.saturating_sub(w))));
                }
                out.push(Line::from(spans));
            }
        }
        self.info(out);
    }

    /// What the companion shows, derived from the conversation state.
    pub(super) fn companion_view(&self) -> companion::View {
        use companion::{Mood, View};
        let since = |t: Instant, s: u64| t.elapsed() < Duration::from_secs(s);
        if self.petted.is_some_and(|t| since(t, 3)) {
            return View { mood: Mood::Love, agent: None, say: Some("thanks!".into()) };
        }
        match &self.phase {
            Phase::Routing { .. } => return View { mood: Mood::Routing, agent: None, say: Some("who's free?".into()) },
            Phase::Running(job) => {
                let say = match self.entries.get(job.entry) {
                    Some(Entry::Turn { reply, .. }) if since(reply.started, 4) || reply.parts.is_empty() => {
                        Some(format!("→ {}", companion::short(job.kind)))
                    }
                    _ => None,
                };
                return View { mood: Mood::Working, agent: Some(job.kind), say };
            }
            Phase::Shell(_) | Phase::Info { .. } | Phase::Guard { .. } | Phase::Fan(_) => {
                return View { mood: Mood::Working, agent: None, say: None }
            }
            Phase::Idle => {}
        }
        let last = self.entries.iter().enumerate().rev().find_map(|(i, e)| match e {
            Entry::Turn { reply, .. } => Some((i, reply)),
            _ => None,
        });
        if let Some((i, r)) = last {
            if r.ended_at.is_some_and(|t| since(t, 5)) {
                let agent = r.decision.as_ref().map(|d| d.profile.agent);
                let say = Some(companion::after_reply(r.state == State::Done, r.state == State::Interrupted, i));
                let mood = if r.state == State::Done { companion::Mood::Happy } else { companion::Mood::Sad };
                return View { mood, agent, say };
            }
        }
        if since(self.buddy_born, 6) {
            return View { mood: Mood::Idle, agent: None, say: Some("hi!".into()) };
        }
        if !since(self.last_key, 120) {
            let z = ["z", "z z", "z z Z"][(self.last_key.elapsed().as_millis() / 700 % 3) as usize];
            return View { mood: Mood::Sleepy, agent: None, say: Some(z.into()) };
        }
        View { mood: Mood::Idle, agent: None, say: None }
    }

    /// Task state file of this conversation: `<work_dir>/state/<conversation id>.md`.
    pub(super) fn state_path(&mut self, env: &Env) -> PathBuf {
        let dir = ensure_work_dir(&self.cwd(env), &env.cfg.chat.work_dir).join("state");
        let _ = std::fs::create_dir_all(&dir);
        let id = self.chat_id.get_or_insert_with(store::new_id).clone();
        dir.join(format!("{id}.md"))
    }

    /// The agent holding the conversation: the one that answered last (not a side question)
    /// and still has its native session; with its configuration and whether that turn ended well.
    pub(super) fn holder(&self) -> Option<(AgentKind, Profile, bool)> {
        self.entries
            .iter()
            .rev()
            .find_map(|e| match e {
                Entry::Turn { reply, .. } if !reply.aside => {
                    reply.decision.as_ref().map(|d| (d.profile.clone(), reply.state == State::Done))
                }
                _ => None,
            })
            .filter(|(p, _)| self.sessions[p.agent as usize].is_some())
            .map(|(p, ok)| (p.agent, p, ok))
    }

    /// Miso's verb for the message of entry `entry`: random per run, stable during the turn.
    pub(super) fn verb(&self, entry: usize) -> &'static str {
        let h = (self.verb_seed ^ (entry as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        VERBS[((h >> 29) % VERBS.len() as u64) as usize]
    }

    pub(super) fn trust_folder(&mut self, env: &Env) {
        match extras::trust(&env.cwd) {
            Ok(()) => {
                self.trusted = true;
                self.permissions = env.cfg.chat.permissions.clone();
                self.info(vec![Line::styled(
                    format!("  trusted: {} · {}", tilde(&env.cwd), permissions_text(&self.permissions)),
                    Style::default().fg(th::ok()),
                )]);
            }
            Err(e) => self.info(vec![Line::styled(format!("  cannot save: {e}"), Style::default().fg(th::due()))]),
        }
    }

    /// The model family a change leads to (None: automatic routing).
    pub(super) fn switch_family(&self, env: &Env, to: &Switch) -> Option<(AgentKind, Option<String>)> {
        match to {
            Switch::Auto => None,
            Switch::Profile(i) => Some((env.cfg.profiles[*i].agent, env.cfg.profiles[*i].model.clone())),
            Switch::Triplet(a, m, ..) => Some((*a, Some(m.clone()))),
            Switch::Acp(_, m) => Some((AgentKind::Acp, m.clone())),
            Switch::Lock(a, m) => Some((*a, m.clone())),
        }
    }

    pub(super) fn apply_switch(&mut self, env: &Env, to: Switch) {
        if !matches!(to, Switch::Auto) {
            self.mark_overridden();
        }
        let ok = Style::default().fg(th::ok());
        match to {
            Switch::Auto => {
                self.profile = None;
                self.triplet = None;
                self.acp = None;
                let still = self
                    .lock
                    .as_ref()
                    .map(|(a, m)| format!(" · still locked on {} (/lock off)", family_label(*a, m.as_deref())))
                    .unwrap_or_default();
                self.info(vec![Line::styled(format!("  automatic routing{still}"), ok)]);
            }
            Switch::Profile(i) => {
                self.profile = Some(i);
                self.triplet = None;
                self.acp = None;
                let p = &env.cfg.profiles[i];
                self.info(vec![Line::styled(format!("  forced profile: {} ({})", p.id, p.label()), ok)]);
            }
            Switch::Triplet(a, m, e, note) => {
                self.triplet = Some((a, m, e));
                self.profile = None;
                self.acp = None;
                self.info(vec![Line::styled(format!("  forced model: {}{note}", self.forced_label(env).unwrap_or_default()), ok)]);
            }
            Switch::Acp(n, m) => {
                self.acp = Some((n, m));
                self.profile = None;
                self.triplet = None;
                self.info(vec![Line::styled(format!("  forced agent: {}", self.forced_label(env).unwrap_or_default()), ok)]);
            }
            Switch::Lock(a, m) => {
                // a forced model would override the lock: the lock replaces it
                self.profile = None;
                self.triplet = None;
                self.acp = None;
                self.info(vec![Line::styled(
                    format!(
                        "  locked on {}: every message stays on it, the router only picks the reasoning effort · /lock off to unlock",
                        family_label(a, m.as_deref())
                    ),
                    ok,
                )]);
                self.lock = Some((a, m));
            }
        }
    }

    /// Change the model, asking first when the new one has another context window than the
    /// one holding the conversation (compact the session, or know what the new one receives).
    pub(super) fn request_switch(&mut self, env: &Env, to: Switch) {
        let (Some((ta, tm)), Some((ha, hp, _))) = (self.switch_family(env, &to), self.holder()) else {
            return self.apply_switch(env, to);
        };
        if ha == ta && hp.model == tm {
            return self.apply_switch(env, to);
        }
        let (used, win) = self.sessions[ha as usize].as_ref().map_or((None, None), |s| s.ctx);
        let cur_w = win.or_else(|| extras::known_window(ha, hp.model.as_deref()));
        let tw = extras::known_window(ta, tm.as_deref());
        let (Some(cw), Some(tw)) = (cur_w, tw) else {
            return self.apply_switch(env, to);
        };
        if cw == tw {
            return self.apply_switch(env, to);
        }
        let (cur, target) = (family_label(ha, hp.model.as_deref()), family_label(ta, tm.as_deref()));
        let mut text = vec![format!("{cur} → {target}: context window {} → {} tokens", tokens(cw), tokens(tw))];
        if let Some(u) = used {
            text.push(format!("The conversation fills {} tokens of {cur}'s window.", tokens(u)));
        }
        let mut opts = vec![];
        if ha == ta && adapters::for_agent(ha).capabilities().compact {
            let must = used.is_some_and(|u| u > tw * 9 / 10);
            text.push(if must {
                format!(
                    "It no longer fits in {target}'s window: the session must be compacted first (summarized by {}).",
                    agents_text(&[ha])
                )
            } else {
                format!("The same session continues with {target}; compacting it first (a summary) leaves it room.")
            });
            opts.push((SwitchOpt::Compact, "Compact the context, then switch".to_string()));
            if !must {
                opts.push((SwitchOpt::Go, "Switch without compacting".to_string()));
            }
        } else {
            text.push(format!(
                "{target} does not share {cur}'s memory: it gets a compacted context, the task state and the latest exchanges sized to its window, not the whole history."
            ));
            opts.push((SwitchOpt::Go, "Switch with the compacted context".to_string()));
        }
        opts.push((SwitchOpt::Cancel, format!("Cancel, stay on {cur}")));
        self.switch_ask = Some(SwitchAsk { to, sel: 0, text, opts });
    }

    pub(super) fn switch_key(&mut self, k: &KeyEvent, env: &Env) {
        let Some(ask) = self.switch_ask.as_mut() else { return };
        let n = ask.opts.len();
        let pick = match k.code {
            KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => {
                ask.sel = (ask.sel + n - 1) % n;
                return;
            }
            KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => {
                ask.sel = (ask.sel + 1) % n;
                return;
            }
            KeyCode::Enter => ask.sel,
            KeyCode::Esc => n - 1,
            KeyCode::Char(c) if c.is_ascii_digit() && (1..=n).contains(&(c as usize - '0' as usize)) => c as usize - '1' as usize,
            _ => return,
        };
        let ask = self.switch_ask.take().expect("checked");
        match ask.opts[pick].0 {
            SwitchOpt::Cancel => self.info(vec![Line::styled("  model unchanged", dim())]),
            SwitchOpt::Go => self.apply_switch(env, ask.to),
            SwitchOpt::Compact => {
                self.after_compact = Some(ask.to);
                self.compact(env, "");
                if !matches!(self.phase, Phase::Info { .. }) {
                    self.after_compact = None;
                }
            }
        }
    }

    /// The question asked in a folder seen for the first time.
    pub(super) fn trust_key(&mut self, k: &KeyEvent, env: &Env) {
        let Some(sel) = self.trust_ask else { return };
        let choice = match k.code {
            KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('j') | KeyCode::Char('k') => {
                self.trust_ask = Some(1 - sel);
                return;
            }
            KeyCode::Enter => sel,
            KeyCode::Char('1') | KeyCode::Char('y') => 0,
            KeyCode::Char('2') | KeyCode::Char('n') | KeyCode::Esc => 1,
            _ => return,
        };
        self.trust_ask = None;
        if choice == 0 {
            self.trust_folder(env);
        } else {
            self.info(vec![Line::styled(
                "  read-only for this run: agents can read the folder, not change it (/trust to change your mind)",
                dim(),
            )]);
        }
    }

    /// `/statusline`: editor, or `/statusline item item…`, `/statusline reset`.
    pub(super) fn statusline_cmd(&mut self, arg: &str) {
        let arg = arg.trim();
        if arg.is_empty() {
            let mut rows: Vec<(String, bool)> = self.status_items.iter().map(|s| (s.clone(), true)).collect();
            for (name, _) in STATUS_ITEMS {
                if !rows.iter().any(|r| r.0 == *name) {
                    rows.push((name.to_string(), false));
                }
            }
            self.status_pick = Some(StatusPick { sel: 0, rows });
            return;
        }
        let items: Vec<String> = if arg == "reset" || arg == "default" {
            STATUS_DEFAULT.iter().map(|s| s.to_string()).collect()
        } else {
            let words: Vec<&str> = arg.split(|c: char| c == ',' || c.is_whitespace()).filter(|w| !w.is_empty()).collect();
            if let Some(bad) = words.iter().find(|w| !STATUS_ITEMS.iter().any(|(n, _)| n == *w)) {
                let names: Vec<&str> = STATUS_ITEMS.iter().map(|(n, _)| *n).collect();
                self.info(vec![Line::styled(format!("  unknown item \"{bad}\": {}", names.join(", ")), Style::default().fg(th::due()))]);
                return;
            }
            words.iter().map(|w| w.to_string()).collect()
        };
        self.set_status_items(items);
    }

    pub(super) fn set_status_items(&mut self, items: Vec<String>) {
        crate::dashboard::save_statusline_setting(&items);
        self.info(vec![Line::styled(
            format!("  status line: {}", if items.is_empty() { "empty".to_string() } else { items.join(" · ") }),
            Style::default().fg(th::ok()),
        )]);
        self.status_items = items;
    }

    /// Editor keys: ↑↓ move, Space shows or hides, Shift-↑↓ (or K J) reorders, Enter saves.
    pub(super) fn status_key(&mut self, k: &KeyEvent) {
        let Some(sp) = &mut self.status_pick else { return };
        let n = sp.rows.len();
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        match k.code {
            KeyCode::Up | KeyCode::Char('K') if shift || k.code == KeyCode::Char('K') => {
                if sp.sel > 0 {
                    sp.rows.swap(sp.sel, sp.sel - 1);
                    sp.sel -= 1;
                }
            }
            KeyCode::Down | KeyCode::Char('J') if shift || k.code == KeyCode::Char('J') => {
                if sp.sel + 1 < n {
                    sp.rows.swap(sp.sel, sp.sel + 1);
                    sp.sel += 1;
                }
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => sp.sel = (sp.sel + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => sp.sel = (sp.sel + 1) % n,
            KeyCode::Char(' ') | KeyCode::Char('x') => sp.rows[sp.sel].1 = !sp.rows[sp.sel].1,
            KeyCode::Char('r') => {
                let def: Vec<String> = STATUS_DEFAULT.iter().map(|s| s.to_string()).collect();
                let mut rows: Vec<(String, bool)> = def.iter().map(|s| (s.clone(), true)).collect();
                for (name, _) in STATUS_ITEMS {
                    if !def.iter().any(|d| d == name) {
                        rows.push((name.to_string(), false));
                    }
                }
                sp.rows = rows;
            }
            KeyCode::Enter => {
                let items: Vec<String> = sp.rows.iter().filter(|r| r.1).map(|r| r.0.clone()).collect();
                self.status_pick = None;
                self.set_status_items(items);
            }
            KeyCode::Esc | KeyCode::Char('q') => self.status_pick = None,
            _ => {}
        }
    }

    pub(super) fn open_theme_picker(&mut self) {
        let follow = crate::dashboard::theme_follows();
        let cur = th::index();
        self.theme_pick = Some(ThemePick { sel: if follow { 0 } else { cur + 1 }, original: cur, original_follow: follow });
    }

    /// Picker keys: moving previews the theme on the whole terminal, Enter keeps it, Esc restores.
    pub(super) fn theme_key(&mut self, k: &KeyEvent) {
        let Some(tp) = &mut self.theme_pick else { return };
        let n = th::themes().len() + 1;
        let preview = |sel: usize| {
            let i = if sel == 0 { th::second_brain().or_else(|| th::by_name("github-dark")).unwrap_or(0) } else { sel - 1 };
            th::set(i);
            apply_colors();
        };
        match k.code {
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                tp.sel = (tp.sel + n - 1) % n;
                preview(tp.sel);
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                tp.sel = (tp.sel + 1) % n;
                preview(tp.sel);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                tp.sel = 0;
                preview(0);
            }
            KeyCode::End | KeyCode::Char('G') => {
                tp.sel = n - 1;
                preview(n - 1);
            }
            KeyCode::Enter => {
                let follow = tp.sel == 0;
                preview(tp.sel);
                crate::dashboard::save_theme_setting(if follow { "follow" } else { th::current().name.as_ref() });
                self.theme_pick = None;
                let t = th::current();
                self.info(vec![Line::from(vec![
                    Span::styled("  theme ", dim()),
                    Span::styled(t.label.as_ref(), bold()),
                    Span::styled(if follow { "  (following second-brain)" } else { "" }, dim()),
                    Span::styled("  · also used by miso dash; lines already shown keep their colours", dim()),
                ])]);
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                th::set(tp.original);
                apply_colors();
                let _ = tp.original_follow;
                self.theme_pick = None;
            }
            _ => {}
        }
    }
}
