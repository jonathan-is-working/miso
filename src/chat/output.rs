use super::*;

impl Chat {
    /// The forced choice, as shown to the user ("claude-opus-high", "codex/gpt-6.2-sol/xhigh").
    pub(super) fn forced_label(&self, env: &Env) -> Option<String> {
        if let Some((n, m)) = &self.acp {
            return Some(format!("acp:{n}/{}", m.as_deref().unwrap_or("default")));
        }
        if let Some((a, m, e)) = &self.triplet {
            return Some(format!("{}/{m}{}", agents_text(&[*a]), e.as_deref().map(|e| format!("/{e}")).unwrap_or_default()));
        }
        self.profile.map(|i| env.cfg.profiles[i].id.clone())
    }

    /// The routing mode for the status line: "agent: codex · gpt-x · high" when forced.
    pub(super) fn mode_text(&self, env: &Env) -> Option<String> {
        if let Some((n, m)) = &self.acp {
            return Some(format!("agent: acp:{n}{}", m.as_ref().map(|m| format!(" · {m}")).unwrap_or_default()));
        }
        let (a, m, e) = match (&self.triplet, self.profile) {
            (Some((a, m, e)), _) => (*a, Some(m.clone()), e.clone()),
            (None, Some(i)) => {
                let p = &env.cfg.profiles[i];
                (p.agent, p.model.clone(), p.effort.clone())
            }
            _ => return None,
        };
        let mut s = format!("agent: {}", agents_text(&[a]));
        for part in [m, e].into_iter().flatten() {
            s.push_str(&format!(" · {part}"));
        }
        Some(s)
    }

    pub(super) fn forced_agent(&self, env: &Env) -> Option<AgentKind> {
        self.acp.as_ref().map(|_| AgentKind::Acp).or(self.triplet.as_ref().map(|t| t.0)).or(self.profile.map(|i| env.cfg.profiles[i].agent))
    }

    pub(super) fn manual(&self, env: &Env) -> ManualChoice {
        if let Some((n, m)) = &self.acp {
            return ManualChoice { profile: None, agent: Some(format!("acp:{n}")), model: m.clone(), effort: None };
        }
        match &self.triplet {
            Some((a, m, e)) => ManualChoice { profile: None, agent: Some(a.to_string()), model: Some(m.clone()), effort: e.clone() },
            None => ManualChoice { profile: self.profile.map(|i| env.cfg.profiles[i].id.clone()), agent: None, model: None, effort: None },
        }
    }

    pub(super) fn catalog(&self) -> Option<crate::catalog::Catalog> {
        self.catalog.lock().ok().and_then(|g| g.clone())
    }

    /// Key that stops a running reply: with vim keys, Esc first leaves Insert mode.
    pub(super) fn stop_key(&self) -> &'static str {
        if self.vim_on && self.vim.mode == vim::Mode::Insert {
            "Ctrl-C"
        } else {
            "Esc"
        }
    }

    /// Block cursor in vim Normal mode, bar in Insert mode, the user's shape otherwise.
    pub(super) fn apply_cursor_shape(&mut self) {
        let want = self.vim_on.then_some(self.vim.mode == vim::Mode::Normal);
        if want.is_some() != self.cursor_block.is_some() || want != self.cursor_block {
            let st = match want {
                Some(true) => SetCursorStyle::SteadyBlock,
                Some(false) => SetCursorStyle::SteadyBar,
                None => SetCursorStyle::DefaultUserShape,
            };
            let _ = execute!(std::io::stdout(), st);
            self.cursor_block = want;
        }
    }

    pub(super) fn flush_pending(&mut self, terminal: &mut DefaultTerminal) {
        // a closed terminal reports 0 rows, and ratatui's insert_before then loops forever
        // (chunks of min(lines, rows) = 0 lines): nothing to write on, drop the lines
        let _ = terminal.autoresize();
        if crate::term_gone() || terminal.size().map_or(true, |s| s.height == 0 || s.width == 0) {
            self.pending.clear();
            return;
        }
        let mut lines = std::mem::take(&mut self.pending);
        // fresh screen: write from the top down into the empty rows above the input area
        if let Some(y) = self.fill {
            let top = terminal.get_frame().area().y;
            let k = (top.saturating_sub(y) as usize).min(lines.len());
            if k > 0 {
                let rest = lines.split_off(k);
                let w = terminal.size().map(|s| s.width).unwrap_or(80);
                let mut buf = ratatui::buffer::Buffer::empty(Rect { x: 0, y, width: w, height: k as u16 });
                let area = buf.area;
                Paragraph::new(std::mem::replace(&mut lines, rest)).style(base()).render(area, &mut buf);
                hide_wide_tails(&mut buf);
                let cells: Vec<(u16, u16, &ratatui::buffer::Cell)> = buf
                    .content
                    .iter()
                    .enumerate()
                    .map(|(i, cell)| {
                        let (x, y) = buf.pos_of(i);
                        (x, y, cell)
                    })
                    .collect();
                let be = terminal.backend_mut();
                let _ = ratatui::backend::Backend::draw(be, cells.into_iter());
                let _ = ratatui::backend::Backend::flush(be);
            }
            let next = y + k as u16;
            self.fill = if next >= top { None } else { Some(next) };
        }
        // the lines below scroll the screen up: the header goes with them
        if let Some(h) = self.header {
            let h = h - lines.len() as i32;
            self.header = if h + companion::ROWS as i32 > 0 { Some(h) } else { None };
        }
        // chunks: insert_before draws through a buffer as tall as the batch
        for chunk in lines.chunks(200) {
            let v = chunk.to_vec();
            let _ = terminal.insert_before(v.len() as u16, |buf| {
                Paragraph::new(v).style(base()).render(buf.area, buf);
                hide_wide_tails(buf);
            });
        }
    }

    pub(super) fn emit(&mut self, lines: Vec<Line<'static>>) {
        self.pending.extend(lines);
    }

    pub(super) fn info(&mut self, lines: Vec<Line<'static>>) {
        self.pending.push(Line::raw(""));
        self.pending.extend(lines);
    }

    pub(super) fn w(&self) -> usize {
        self.width.max(20) as usize
    }

    /// The banner text beside the companion (5 rows).
    /// Three short lines, like Claude Code's: name and version, agents and permissions, folder.
    pub(super) fn header_text(&self, env: &Env) -> Vec<Line<'static>> {
        let mut agents = vec![];
        for (i, a) in ["claude", "codex", "agy"].iter().enumerate() {
            if i > 0 {
                agents.push(Span::styled(" · ", dim()));
            }
            agents.push(Span::styled(a.to_string(), Style::default().fg(th::agent(a))));
        }
        agents.push(Span::styled(format!(" · permissions {}", self.permissions), dim()));
        let home = std::env::var("HOME").unwrap_or_default();
        let project = match env.project.strip_prefix(&home) {
            Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => format!("~{rest}"),
            _ => env.project.clone(),
        };
        vec![
            Line::from(vec![
                Span::styled("Miso", Style::default().fg(th::text()).add_modifier(Modifier::BOLD)),
                Span::styled(format!(" v{}", env!("CARGO_PKG_VERSION")), dim()),
            ]),
            Line::from(agents),
            Line::styled(project, dim()),
        ]
    }

    pub(super) fn header_lines(&self, env: &Env) -> Vec<Line<'static>> {
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
        let sprite = self.buddy_on && self.width >= companion::MIN_TERM_WIDTH;
        let how = match (sprite, kitty::cell_px().is_some()) {
            (false, _) => companion::Sprite::Hidden,
            (true, true) => companion::Sprite::Image,
            (true, false) => companion::Sprite::Text,
        };
        companion::header(&self.companion_view(), self.buddy_kind, ms, self.header_text(env), self.w(), how)
    }

    pub(super) fn welcome(&mut self, env: &Env) {
        let mut l = self.header_lines(env);
        l.push(Line::raw(""));
        self.emit(l);
    }

    /// Repaint the header where it is on screen (animation); only its visible rows.
    pub(super) fn paint_header(&mut self, terminal: &mut DefaultTerminal, env: &Env) {
        let Some(top) = self.header else { return };
        if !self.pending.is_empty() {
            return;
        }
        // not before it is written, and never over the input area
        let limit = match self.fill {
            Some(y) => y as i32,
            None => terminal.get_frame().area().y as i32,
        };
        let lines = self.header_lines(env);
        let first = (-top).max(0) as usize;
        let rows: Vec<Line<'static>> =
            lines.into_iter().enumerate().filter(|(i, _)| *i >= first && top + (*i as i32) < limit).map(|(_, l)| l).collect();
        if rows.is_empty() {
            return;
        }
        let w = terminal.size().map(|s| s.width).unwrap_or(80);
        let mut buf = ratatui::buffer::Buffer::empty(Rect { x: 0, y: (top + first as i32) as u16, width: w, height: rows.len() as u16 });
        let area = buf.area;
        Paragraph::new(rows).style(base()).render(area, &mut buf);
        hide_wide_tails(&mut buf);
        let cells: Vec<(u16, u16, &ratatui::buffer::Cell)> = buf
            .content
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let (x, y) = buf.pos_of(i);
                (x, y, cell)
            })
            .collect();
        let be = terminal.backend_mut();
        let _ = ratatui::backend::Backend::hide_cursor(be);
        let _ = ratatui::backend::Backend::draw(be, cells.into_iter());
        let _ = ratatui::backend::Backend::flush(be);
        self.paint_image(top, limit);
    }

    /// kitty: the companion as a picture over the header's first cells (re-sent only when the
    /// frame changes; left in place, and scrolled by kitty, once the header leaves the screen).
    pub(super) fn paint_image(&mut self, top: i32, limit: i32) {
        let shown = self.buddy_on && self.width >= companion::MIN_TERM_WIDTH;
        let Some(cell) = kitty::cell_px().filter(|_| shown) else {
            if self.img_key.take().is_some() {
                let _ = std::io::stdout().write_all(&kitty::clear());
                let _ = std::io::stdout().flush();
            }
            return;
        };
        if top < 0 || top + companion::ROWS as i32 > limit {
            return;
        }
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
        let (key, w, h, px) = companion::image(self.buddy_kind, &self.companion_view(), ms);
        if self.img_key.as_deref() == Some(key.as_str()) {
            return;
        }
        let (cols, rows) = (companion::WIDTH as u32, companion::ROWS as u32);
        let (iw, ih, data) = kitty::rgba(w, h, &px, cols, rows, cell);
        let mut out = std::io::stdout();
        let _ = write!(out, "\x1b7\x1b[{};1H", top + 1);
        let _ = out.write_all(&kitty::place(iw, ih, &data, cols, rows));
        let _ = write!(out, "\x1b8");
        let _ = out.flush();
        self.img_key = Some(key);
    }

    pub(super) fn reply_collapsed(&self, entry: usize) -> bool {
        matches!(self.entries.get(entry), Some(Entry::Turn { reply, .. }) if reply.collapsed)
    }

    /// Ctrl-T: reviewer passes in full / as one line each, from the next one on.
    pub(super) fn toggle_passes(&mut self) {
        self.passes_open = !self.passes_open;
        self.flash = Some((
            if self.passes_open {
                "review passes: in full from now on (Ctrl-T to fold them again)".to_string()
            } else {
                "review passes: one line each from now on (Ctrl-T to unfold)".to_string()
            },
            false,
        ));
    }

    pub(super) fn reply_mut(&mut self, entry: usize) -> Option<&mut Reply> {
        match self.entries.get_mut(entry) {
            Some(Entry::Turn { reply, .. }) => Some(reply),
            _ => None,
        }
    }

    /// The conversation full screen, `up` lines above its end.
    pub(super) fn open_history(&mut self, up: usize) {
        let rows = self.term_h.saturating_sub(1) as usize;
        let lines = self.conversation_lines(self.w(), false);
        // nothing above the screen: nothing to scroll back to
        if lines.len() > rows.saturating_sub(VIEW_H as usize) {
            self.hist = Some(history::History::new(lines, self.width, rows, up));
        }
    }

    pub(super) fn busy(&self) -> bool {
        !matches!(self.phase, Phase::Idle)
    }

    /// Write the finished parts of a reply to the scrollback.
    pub(super) fn sync(&mut self, entry: usize) {
        let w = self.w();
        let root = self.root.clone();
        let full = self.tools_full;
        let Some(Entry::Turn { reply, .. }) = self.entries.get_mut(entry) else { return };
        if reply.collapsed {
            // a reviewer pass shown as one line: its verdict line says it all
            (reply.head_done, reply.committed, reply.text_lines) = (true, reply.parts.len(), 0);
            reply.foot_done |= reply.ended();
            return;
        }
        let mut out = vec![];
        if !reply.head_done && (reply.decision.is_some() || reply.ended()) {
            out.extend(render_head(reply, w));
            reply.head_done = true;
        }
        let running = reply.state == State::Running;
        while reply.committed < reply.parts.len() {
            let i = reply.committed;
            let end = segment_end(&reply.parts, i, full);
            // a review pass answers in JSON: its verdict is shown formatted, not as it streams
            if reply.review && matches!(&reply.parts[i..end], [Part::Text(_)]) {
                reply.committed = end;
                reply.text_lines = 0;
                continue;
            }
            let seg = &reply.parts[i..end];
            let last = end == reply.parts.len();
            if last && running {
                if let [Part::Text(t)] = seg {
                    // the text being written: its finished paragraphs go to the scrollback now
                    let b = stable_prefix(t);
                    if b > 0 {
                        let lines = markdown::render(&t[..b], w, "  ", &root);
                        if lines.len() > reply.text_lines {
                            if reply.text_lines == 0 {
                                out.push(Line::raw(""));
                            }
                            let n = lines.len();
                            out.extend(lines.into_iter().skip(reply.text_lines));
                            reply.text_lines = n;
                        }
                    }
                    break;
                }
            }
            // a group of tools may still grow; a running command waits for its result
            let group = seg.len() > 1 || (!full && matches!(&seg[0], Part::Tool(t) if quiet(t)));
            if running && ((group && last) || seg.iter().any(|p| matches!(p, Part::Tool(t) if t.pending()))) {
                break;
            }
            match seg {
                // a text partly written already: only its rest
                [Part::Text(t)] if reply.text_lines > 0 => {
                    out.extend(markdown::render(t, w, "  ", &root).into_iter().skip(reply.text_lines))
                }
                _ => out.extend(render_segment(seg, w, &root, full, None)),
            }
            reply.text_lines = 0;
            reply.committed = end;
        }
        if reply.ended() && !reply.foot_done {
            out.extend(render_foot(reply, w));
            reply.foot_done = true;
        }
        self.pending.extend(out);
    }
}
