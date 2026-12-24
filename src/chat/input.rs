use super::*;

impl Chat {
    pub(super) fn on_event(&mut self, ev: Event, env: &Env) -> Act {
        if let Some(h) = self.hist.as_mut() {
            let out = match &ev {
                Event::Key(k) if k.kind != KeyEventKind::Release => h.key(k),
                Event::Mouse(m) => h.mouse(m),
                Event::Paste(_) => history::Out::Close,
                _ => history::Out::Stay,
            };
            match out {
                history::Out::Stay => return Act::None,
                history::Out::Close => {
                    self.hist = None;
                    if !matches!(ev, Event::Paste(_)) {
                        return Act::None;
                    }
                }
                history::Out::Type => self.hist = None,
            }
        }
        match ev {
            Event::Mouse(m) => {
                if m.kind == ratatui::crossterm::event::MouseEventKind::ScrollUp {
                    self.open_history(3);
                }
            }
            Event::Paste(s) => {
                // a dropped or pasted image file is attached, not typed
                if let Some(p) = extras::image_path(&s, &self.cwd(env)) {
                    self.attach(p);
                    return Act::None;
                }
                if let Some(q) = self.search.as_mut() {
                    q.query.push_str(&s.replace(['\r', '\n'], " "));
                    self.search_step(false);
                    return Act::None;
                }
                let s: String = s.chars().filter(|c| *c != '\r').collect();
                // a large block becomes a marker; the text is put back when sent
                let s = if extras::is_large_paste(&s) { extras::store_paste(&s) } else { s };
                for ch in s.chars() {
                    self.insert(if ch == '\t' { ' ' } else { ch });
                }
                self.refresh_popup(env);
            }
            Event::FocusGained => {
                self.focused = Some(true);
                self.clip_focus.store(true, Ordering::Relaxed);
            }
            Event::FocusLost => {
                self.focused = Some(false);
                self.clip_focus.store(false, Ordering::Relaxed);
            }
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                self.last_key = Instant::now();
                let a = self.on_key(k, env);
                self.refresh_popup(env);
                return a;
            }
            _ => {}
        }
        Act::None
    }

    pub(super) fn on_key(&mut self, k: KeyEvent, env: &Env) -> Act {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        self.flash = None;
        let ctrl_c = ctrl && k.code == KeyCode::Char('c');
        // the approval panel takes its own keys; letters still go to the input box (to type the
        // next message, queued)
        if !self.approvals.is_empty() && !ctrl_c && self.approval_key(&k) {
            return Act::None;
        }
        if self.trust_ask.is_some() && !ctrl_c {
            self.trust_key(&k, env);
            return Act::None;
        }
        if self.wt_ask.is_some() && !ctrl_c {
            self.wt_key(&k, env);
            return Act::None;
        }
        if self.switch_ask.is_some() && !ctrl_c {
            self.switch_key(&k, env);
            return Act::None;
        }
        if self.theme_pick.is_some() {
            self.theme_key(&k);
            return Act::None;
        }
        if self.status_pick.is_some() {
            self.status_key(&k);
            return Act::None;
        }
        if self.agent_pick.is_some() && !ctrl_c {
            self.agent_pick_key(&k, env);
            return Act::None;
        }
        if let Some(mp) = self.model_pick.as_mut() {
            if let Some(done) = mp.key(&k) {
                self.model_pick = None;
                let from_picker = std::mem::take(&mut self.picker_flow);
                match done {
                    None if from_picker => self.open_agent_picker(env),
                    None => {}
                    Some(modelpick::Pick::Auto) => {
                        self.lock = None;
                        if from_picker {
                            self.remember(env, None);
                        }
                        self.request_switch(env, Switch::Auto);
                    }
                    Some(modelpick::Pick::Use(a, m, e)) => {
                        if from_picker {
                            self.remember(env, Some((a, Some(m.clone()), e.clone())));
                        }
                        self.request_switch(env, Switch::Triplet(a, m, e, String::new()))
                    }
                    Some(modelpick::Pick::Acp(n, m)) => {
                        if from_picker {
                            self.remember_acp(env, &n, m.clone());
                        }
                        self.request_switch(env, Switch::Acp(n, m))
                    }
                    Some(modelpick::Pick::Lock(a, m)) => self.request_switch(env, Switch::Lock(a, Some(m))),
                }
            }
            return Act::None;
        }
        if self.search.is_some() {
            self.search_key(&k);
            return Act::None;
        }
        // Ctrl-R: reverse search in the history (vim's own Ctrl-R, redo, stays in Normal mode)
        if ctrl && k.code == KeyCode::Char('r') && !(self.vim_on && self.vim.mode == vim::Mode::Normal) {
            self.search = Some(Search { query: String::new(), at: None, saved: self.input_str() });
            return Act::None;
        }
        if ctrl && k.code == KeyCode::Char('v') {
            match extras::clipboard_image() {
                Ok(p) => self.attach(p),
                Err(e) => self.flash = Some((format!("Ctrl-V: {e} (text is pasted with the terminal's own paste)"), false)),
            }
            return Act::None;
        }
        // completion popup first
        if self.popup.is_some() {
            match k.code {
                KeyCode::Up => {
                    let p = self.popup.as_mut().expect("popup");
                    p.sel = p.sel.checked_sub(1).unwrap_or(p.items.len().saturating_sub(1));
                    return Act::None;
                }
                KeyCode::Down => {
                    let p = self.popup.as_mut().expect("popup");
                    p.sel = (p.sel + 1) % p.items.len().max(1);
                    return Act::None;
                }
                KeyCode::Esc => {
                    self.popup = None;
                    self.popup_dismissed = Some(self.input_str());
                    return Act::None;
                }
                KeyCode::Tab => {
                    self.accept_popup();
                    return Act::None;
                }
                KeyCode::Enter if !k.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) => {
                    let kind = self.popup.as_ref().map(|p| p.kind);
                    // the typed token is already the selected item: Enter sends
                    let typed = self.popup.as_ref().is_some_and(|p| {
                        let tok: String = self.input[p.start..self.cursor].iter().collect();
                        p.items.get(p.sel).is_some_and(|it| it.insert == tok)
                    });
                    if typed && kind != Some(PopKind::Arg) {
                        self.popup = None;
                        return self.submit(env);
                    }
                    let run = self.accept_popup();
                    // a command without arguments or a completed argument runs right away
                    if run || kind == Some(PopKind::Arg) {
                        return self.submit(env);
                    }
                    return Act::None;
                }
                _ => {}
            }
        }
        if self.vim_on {
            // Esc in Normal mode with nothing pending stops a running reply (below)
            let stop = self.vim.mode == vim::Mode::Normal && k.code == KeyCode::Esc && self.vim.pending_text().is_empty();
            if !stop {
                let mut buf = std::mem::take(&mut self.input);
                let mut cur = self.cursor;
                let out = self.vim.key(&k, &mut buf, &mut cur);
                self.input = buf;
                self.cursor = cur.min(self.input.len());
                match out {
                    vim::Out::Handled => return Act::None,
                    vim::Out::Submit => return self.submit(env),
                    vim::Out::History(d) => {
                        self.history_move(d);
                        if self.vim.mode == vim::Mode::Normal {
                            self.cursor = self.input.len().saturating_sub(1);
                        }
                        return Act::None;
                    }
                    vim::Out::Pass => {}
                }
            }
        }
        match k.code {
            KeyCode::Char('q') if ctrl => return Act::Quit,
            KeyCode::Char('c') if ctrl => {
                if self.busy() {
                    self.cancel();
                } else if !self.input.is_empty() {
                    self.set_input("");
                } else {
                    return Act::Quit;
                }
            }
            KeyCode::Esc if self.busy() => self.cancel(),
            KeyCode::Up if k.modifiers.contains(KeyModifiers::ALT) && !self.queue.is_empty() => {
                if let Some(q) = self.queue.pop_back() {
                    self.set_input(&q);
                }
            }
            KeyCode::PageUp => self.open_history(self.term_h.saturating_sub(3) as usize),
            KeyCode::Char('f') if ctrl => self.cycle_tier(),
            // Ctrl-E is taken (end of line): Ctrl-T unfolds the review passes
            KeyCode::Char('t') if ctrl => self.toggle_passes(),
            KeyCode::Char('o') if ctrl => return self.guard_idle(Act::Native, "open the native TUI"),
            KeyCode::Char('d') if ctrl => return self.guard_idle(Act::Dashboard, "open the dashboard"),
            KeyCode::Char('s') if ctrl => return self.guard_idle(Act::Sessions, "open the sessions"),
            KeyCode::Enter if k.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) => self.insert('\n'),
            KeyCode::Char('j') if ctrl => self.insert('\n'),
            KeyCode::Enter => {
                // trailing backslash = new line (as in claude)
                if self.cursor > 0 && self.cursor == self.input.len() && self.input[self.cursor - 1] == '\\' {
                    self.input.pop();
                    self.cursor -= 1;
                    self.insert('\n');
                } else {
                    return self.submit(env);
                }
            }
            // as in Claude Code: Shift-Tab cycles the mode (edits → auto → plan)
            KeyCode::BackTab => self.cycle_mode(),
            KeyCode::Char('m') if k.modifiers.contains(KeyModifiers::ALT) => self.cycle_profile(env),
            // while an agent works, Tab queues the message instead of sending it into the turn
            KeyCode::Tab if self.busy() && !self.input.is_empty() => self.enqueue(),
            KeyCode::Backspace if self.cursor == 0 && self.input.is_empty() && !self.images.is_empty() => {
                self.images.pop();
            }
            KeyCode::Up if !self.input.contains(&'\n') => self.history_move(-1),
            KeyCode::Down if !self.input.contains(&'\n') => self.history_move(1),
            KeyCode::Char('u') if ctrl => {
                self.input.drain(..self.cursor);
                self.cursor = 0;
            }
            KeyCode::Char('k') if ctrl => self.input.truncate(self.cursor),
            KeyCode::Char('w') if ctrl => {
                let mut i = self.cursor;
                while i > 0 && self.input[i - 1].is_whitespace() {
                    i -= 1;
                }
                while i > 0 && !self.input[i - 1].is_whitespace() {
                    i -= 1;
                }
                self.input.drain(i..self.cursor);
                self.cursor = i;
            }
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.input.len(),
            KeyCode::Char(ch) if !ctrl => self.insert(ch),
            KeyCode::Backspace if self.cursor > 0 => {
                // a paste marker goes as a whole
                let start = self.marker_at(|_, e| e == self.cursor).map_or(self.cursor - 1, |(s, _)| s);
                self.input.drain(start..self.cursor);
                self.cursor = start;
            }
            KeyCode::Delete if self.cursor < self.input.len() => {
                let end = self.marker_at(|s, _| s == self.cursor).map_or(self.cursor + 1, |(_, e)| e);
                self.input.drain(self.cursor..end);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.len()),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.len(),
            _ => {}
        }
        Act::None
    }

    pub(super) fn guard_idle(&mut self, a: Act, what: &str) -> Act {
        if self.busy() {
            self.flash = Some((format!("Wait for the reply to finish (or press Esc) to {what}."), true));
            Act::None
        } else {
            a
        }
    }

    pub(super) fn insert(&mut self, ch: char) {
        self.input.insert(self.cursor, ch);
        self.cursor += 1;
        self.hist_pos = None;
    }

    /// The paste marker of the input (char positions start..end) matching `f`.
    pub(super) fn marker_at(&self, f: impl Fn(usize, usize) -> bool) -> Option<(usize, usize)> {
        let text = self.input_str();
        let ch = |b: usize| text[..b].chars().count();
        extras::paste_markers(&text).into_iter().map(|(s, e, _)| (ch(s), ch(e))).find(|&(s, e)| f(s, e))
    }

    pub(super) fn input_str(&self) -> String {
        self.input.iter().collect()
    }

    pub(super) fn set_input(&mut self, s: &str) {
        self.input = s.chars().collect();
        self.cursor = self.input.len();
    }

    /// Queue the input: sent when the agent is done (Alt-↑ takes the last one back).
    pub(super) fn enqueue(&mut self) {
        let text = self.input_str().trim().to_string();
        if text.is_empty() {
            return;
        }
        self.popup = None;
        self.queue.push_back(text);
        self.set_input("");
        self.vim.reset();
    }

    /// Send `text` into the running codex turn (`turn/steer`); false when not possible.
    pub(super) fn steer(&mut self, text: &str) -> bool {
        // a reviewer is not steered, and nothing joins a multi-pass command: the message waits
        if self.chain.is_some() {
            return false;
        }
        let Phase::Running(job) = &self.phase else { return false };
        if self.entries.get(job.entry).is_some_and(|e| matches!(e, Entry::Turn { reply, .. } if reply.review || reply.aside)) {
            return false;
        }
        if job.interrupt.is_some() || !job.ctl.as_ref().is_some_and(|c| c.steer(text)) {
            return false;
        }
        let entry = job.entry;
        if let Some(rep) = self.reply_mut(entry) {
            rep.streaming = false;
            rep.parts.push(Part::Steer(text.to_string()));
        }
        self.sync(entry);
        true
    }

    pub(super) fn attach(&mut self, p: PathBuf) {
        if self.images.len() >= 8 {
            self.flash = Some(("8 images at most per message".into(), true));
            return;
        }
        self.flash = Some((
            format!(
                "image attached: {} (Backspace on an empty line removes it)",
                p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
            ),
            false,
        ));
        self.images.push(p);
    }

    /// Ctrl-F: standard → high → max → eco → standard.
    pub(super) fn cycle_tier(&mut self) {
        self.set_tier(self.tier.next());
        self.flash = Some((format!("routing: {}", self.tier.label()), self.tier.is_eco()));
    }

    /// Shift-Tab: all → plan (read-only) → edits → auto → all.
    pub(super) fn cycle_mode(&mut self) {
        if !self.trusted {
            self.flash = Some(("This folder is not trusted yet: /trust to let agents edit it.".into(), true));
            return;
        }
        self.permissions = match self.permissions.as_str() {
            "all" => "read",
            "read" => "edits",
            "edits" => "auto",
            _ => "all",
        }
        .into();
        self.flash = Some((format!("mode: {}", mode_label(&self.permissions)), self.permissions == "all"));
    }

    pub(super) fn search_step(&mut self, older: bool) {
        let Some(q) = self.search.as_mut() else { return };
        let before = match (q.at, older) {
            (Some(i), true) => i,
            _ => self.history.len(),
        };
        if let Some(i) = extras::search(&self.history, &q.query, before) {
            q.at = Some(i);
        } else if !older {
            q.at = None;
        }
    }

    pub(super) fn search_key(&mut self, k: &KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('r') if ctrl => self.search_step(true),
            KeyCode::Esc => {
                let q = self.search.take().expect("search");
                self.set_input(&q.saved);
            }
            KeyCode::Char('c' | 'g') if ctrl => {
                let q = self.search.take().expect("search");
                self.set_input(&q.saved);
            }
            KeyCode::Enter | KeyCode::Tab | KeyCode::Right | KeyCode::Left => {
                let q = self.search.take().expect("search");
                let found = q.at.map(|i| self.history[i].clone()).unwrap_or(q.saved);
                self.set_input(&found);
                self.popup_dismissed = Some(found);
            }
            KeyCode::Backspace => {
                if let Some(q) = self.search.as_mut() {
                    q.query.pop();
                }
                self.search_step(false);
            }
            KeyCode::Char(ch) if !ctrl => {
                if let Some(q) = self.search.as_mut() {
                    q.query.push(ch);
                }
                self.search_step(false);
            }
            _ => {}
        }
    }

    pub(super) fn history_move(&mut self, d: isize) {
        if self.history.is_empty() {
            return;
        }
        let n = self.history.len();
        let pos = match (self.hist_pos, d < 0) {
            (None, true) => Some(n - 1),
            (None, false) => None,
            (Some(p), true) => Some(p.saturating_sub(1)),
            (Some(p), false) if p + 1 < n => Some(p + 1),
            (Some(_), false) => None,
        };
        let s = pos.map(|p| self.history[p].clone()).unwrap_or_default();
        self.set_input(&s);
        self.hist_pos = pos;
        // browsing history must not pop completion lists up
        self.popup_dismissed = Some(s);
    }

    /// Maj-Tab: auto → each enabled profile → auto.
    pub(super) fn cycle_profile(&mut self, env: &Env) {
        let next = |from: usize| (from..env.cfg.profiles.len()).find(|&i| env.cfg.profiles[i].enabled);
        self.mark_overridden();
        self.triplet = None;
        self.acp = None;
        self.profile = match self.profile {
            None => next(0),
            Some(i) => next(i + 1),
        };
    }

    pub(super) fn refresh_popup(&mut self, env: &Env) {
        let input = self.input_str();
        if self.popup_dismissed.as_deref() == Some(input.as_str()) {
            self.popup = None;
            return;
        }
        self.popup_dismissed = None;
        let before: String = self.input[..self.cursor].iter().collect();
        let start = before.rfind(char::is_whitespace).map(|i| before[..i].chars().count() + 1).unwrap_or(0);
        let token: String = self.input[start..self.cursor].iter().collect();
        let prev = self.popup.as_ref().map(|p| (p.kind, p.sel));
        let mut items: Vec<PopItem> = vec![];
        let mut kind = PopKind::Command;

        // arguments of /model and /permissions
        let arg_of = |cmd: &str| before.strip_prefix(&format!("/{cmd} ")).filter(|r| !r.contains(char::is_whitespace)).map(String::from);
        if let Some(q) = arg_of("model") {
            kind = PopKind::Arg;
            let mut all =
                vec![PopItem { insert: "auto".into(), label: "auto".into(), detail: "automatic routing (selector + quotas)".into() }];
            all.extend(env.cfg.profiles.iter().filter(|p| p.enabled).map(|p| PopItem {
                insert: p.id.clone(),
                label: p.id.clone(),
                detail: format!("profile · {}", p.label()),
            }));
            // every native model × effort, as in the CLIs' own /model menus
            if let Some(cat) = self.catalog() {
                for m in &cat.models {
                    let a = agents_text(&[m.agent]);
                    let desc = if m.description.is_empty() || m.description == m.label {
                        m.label.clone()
                    } else {
                        format!("{} — {}", m.label, m.description)
                    };
                    if m.efforts.is_empty() {
                        all.push(PopItem { insert: format!("{a}/{}", m.id), label: format!("{a}/{}", m.id), detail: desc });
                    } else {
                        for e in &m.efforts {
                            let def = if m.default_effort.as_deref() == Some(e.as_str()) { " (default)" } else { "" };
                            all.push(PopItem {
                                insert: format!("{a}/{}/{e}", m.id),
                                label: format!("{a}/{}/{e}", m.id),
                                detail: format!("{e}{def} · {desc}"),
                            });
                        }
                    }
                }
            }
            items = complete::best(&q, &all, |i| i.label.as_str(), 200).into_iter().cloned().collect();
        } else if let Some(q) = arg_of("lock") {
            kind = PopKind::Arg;
            let mut all = vec![PopItem { insert: "off".into(), label: "off".into(), detail: "unlock: automatic routing again".into() }];
            let mut seen = std::collections::HashSet::new();
            let mut add = |a: AgentKind, m: Option<&str>, detail: String| {
                let l = family_label(a, m);
                if seen.insert(l.clone()) {
                    all.push(PopItem { insert: l.clone(), label: l, detail });
                }
            };
            for p in env.cfg.profiles.iter().filter(|p| p.enabled) {
                add(p.agent, p.model.as_deref(), format!("profile {}", p.id));
            }
            if let Some(cat) = self.catalog() {
                for m in &cat.models {
                    let w = extras::known_window(m.agent, Some(&m.id)).map(|w| format!(" · {} window", tokens(w))).unwrap_or_default();
                    add(m.agent, Some(&m.id), format!("{}{w}", m.label));
                }
            }
            items = complete::best(&q, &all, |i| i.label.as_str(), 200).into_iter().cloned().collect();
        } else if let Some(q) = arg_of("resume") {
            kind = PopKind::Arg;
            let all: Vec<PopItem> = store::list(Some(&env.project))
                .iter()
                .map(|c| PopItem {
                    insert: c.id.clone(),
                    label: adapters::short(&c.title, 40),
                    detail: format!("{} · {} msg · {}", store::ago(c.updated_at), c.messages(), c.agents().join(", ")),
                })
                .collect();
            items = complete::best(&q, &all, |i| i.label.as_str(), 50).into_iter().cloned().collect();
        } else if let Some(q) = arg_of("theme") {
            kind = PopKind::Arg;
            let sb = th::second_brain().map(|i| th::themes()[i].label.as_ref()).unwrap_or("—");
            let mut all = vec![PopItem { insert: "follow".into(), label: "follow".into(), detail: format!("follow second-brain ({sb})") }];
            all.extend(th::themes().iter().map(|t| PopItem { insert: t.name.to_string(), label: t.name.to_string(), detail: t.label.to_string() }));
            items = complete::best(&q, &all, |i| i.label.as_str(), 50).into_iter().cloned().collect();
        } else if let Some(q) = arg_of("vim") {
            kind = PopKind::Arg;
            let all: Vec<PopItem> = [("on", "Normal / Insert modes, vim motions and operators"), ("off", "plain line editing")]
                .iter()
                .map(|(v, d)| PopItem { insert: v.to_string(), label: v.to_string(), detail: d.to_string() })
                .collect();
            items = complete::best(&q, &all, |i| i.label.as_str(), 2).into_iter().cloned().collect();
        } else if let Some(q) = arg_of("permissions") {
            kind = PopKind::Arg;
            let all: Vec<PopItem> = ["all", "read", "edits", "auto"]
                .iter()
                .map(|l| PopItem { insert: l.to_string(), label: l.to_string(), detail: permissions_text(l).to_string() })
                .collect();
            items = complete::best(&q, &all, |i| i.label.as_str(), 3).into_iter().cloned().collect();
        } else if let Some(q) = token.strip_prefix('/').filter(|_| start == 0) {
            let mut all: Vec<PopItem> = complete::COMMANDS
                .iter()
                .map(|c| PopItem {
                    insert: format!("/{}", c.name),
                    label: format!("/{} {}", c.name, c.args).trim_end().to_string(),
                    detail: c.help.to_string(),
                })
                .collect();
            all.extend(self.skills.iter().map(|s| PopItem {
                insert: format!("/{}", s.name),
                label: format!("/{}", s.name),
                detail: format!("skill · {} · {}", agents_text(&s.agents), s.description),
            }));
            all.extend(self.commands.iter().map(|c| PopItem {
                insert: format!("/{}", c.name),
                label: format!("/{}", c.name),
                detail: format!("prompt · {}", c.description),
            }));
            items = complete::best(q, &all, |i| &i.insert[1..], 50).into_iter().cloned().collect();
        } else if let Some(q) = token.strip_prefix('$') {
            kind = PopKind::Skill;
            let all: Vec<PopItem> = self
                .skills
                .iter()
                .map(|s| PopItem {
                    insert: format!("${}", s.name),
                    label: format!("${}", s.name),
                    detail: format!("{} · {}", agents_text(&s.agents), s.description),
                })
                .collect();
            items = complete::best(q, &all, |i| &i.insert[1..], 50).into_iter().cloned().collect();
        } else if let Some(q) = token.strip_prefix('@') {
            kind = PopKind::File;
            let files = self.files.files();
            items = complete::best(q, files, |s| s.as_str(), 50)
                .into_iter()
                .map(|f| PopItem { insert: format!("@{f}"), label: f.clone(), detail: String::new() })
                .collect();
        }
        if items.is_empty() {
            self.popup = None;
            return;
        }
        let sel = match prev {
            Some((k, s)) if k == kind => s.min(items.len() - 1),
            _ => 0,
        };
        let start = if kind == PopKind::Arg { before.rfind(' ').map(|i| before[..i].chars().count() + 1).unwrap_or(0) } else { start };
        self.popup = Some(Popup { kind, start, items, sel });
    }

    /// Insert the selected completion; true when it is a command to run now.
    pub(super) fn accept_popup(&mut self) -> bool {
        let Some(p) = self.popup.take() else { return false };
        let Some(it) = p.items.get(p.sel) else { return false };
        let mut ins = it.insert.clone();
        let mut run = false;
        if p.kind == PopKind::Command {
            match complete::command(&ins[1..]) {
                Some(c) if c.args.is_empty() => run = true,
                _ => ins.push(' '), // command arguments or skill text follow
            }
        } else if !ins.ends_with('/') && p.kind != PopKind::Arg {
            ins.push(' ');
        }
        let tail: Vec<char> = self.input[self.cursor..].to_vec();
        self.input.truncate(p.start);
        self.input.extend(ins.chars());
        self.cursor = self.input.len();
        self.input.extend(tail);
        // a completed argument should not reopen its list (commands and directories should)
        if p.kind == PopKind::Arg {
            self.popup_dismissed = Some(self.input_str());
        }
        run
    }
}
