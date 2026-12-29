use std::collections::VecDeque;

use crate::terminal::ScreenDims as _;
use crate::terminal::{
    build_row, cell_prefix, char_after_cell_end, char_at_cell_start, detect_scroll,
    highlight_plain_output, render_term_span, scan_action_links, BuiltScreen, CsiState, HistLine, Line,
    TermBuffer, MAX_HISTORY, RAW_CAP,
};
use crate::ui::TermMatch;

/// History-mode match cap. A single letter can hit millions of times across a
/// 100k-line scrollback, and each hit is an owned (usize, usize, usize)
/// collected behind the UI-thread lock — enough to allocate hundreds of MB
/// and stall the output pump for the whole scan. Scanning stops at the first
/// `MAX_FIND_POSITIONS` hits, which is far beyond any navigation a person
/// reaches; the counter then reports that ceiling instead of the true total.
const MAX_FIND_POSITIONS: usize = 50_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalQuery {
    Status,
    CursorPosition { private: bool },
    PrimaryDeviceAttributes,
    /// XTQMODKEYS `CSI ? 4 m`: the program asks for the modifyOtherKeys level,
    /// answered with the XTMODKEYS form `CSI > 4 ; n m`.
    ModifyOtherKeys,
}

/// Char indices where `q` (already ASCII-lowercased) starts in `line`,
/// non-overlapping, comparing ASCII case-insensitively (#535).
fn match_starts<'a>(line: &'a str, q: &'a [char]) -> impl Iterator<Item = usize> + 'a {
    let lower: Vec<char> = line.chars().map(|c| c.to_ascii_lowercase()).collect();
    let mut i = 0usize;
    std::iter::from_fn(move || {
        while i + q.len() <= lower.len() {
            if lower[i..i + q.len()] == q[..] {
                let start = i;
                i += q.len();
                return Some(start);
            }
            i += 1;
        }
        None
    })
}

fn terminal_query(sequence: &[u8]) -> Option<TerminalQuery> {
    match sequence {
        b"\x1b[5n" => Some(TerminalQuery::Status),
        b"\x1b[6n" => Some(TerminalQuery::CursorPosition { private: false }),
        b"\x1b[?6n" => Some(TerminalQuery::CursorPosition { private: true }),
        b"\x1b[c" | b"\x1b[0c" => Some(TerminalQuery::PrimaryDeviceAttributes),
        b"\x1b[?4m" => Some(TerminalQuery::ModifyOtherKeys),
        _ => None,
    }
}

/// Append every case-insensitive occurrence of `q` (already lowercased) in
/// `text` to `out` as (abs_row, char_start, char_len). Byte/char conversion is
/// done on the lowercased copy so CJK queries keep their column alignment.
fn collect_ci_matches(
    text: &str,
    q: &str,
    abs_row: usize,
    q_chars: usize,
    out: &mut Vec<(usize, usize, usize)>,
) {
    // Fast path: terminal output is overwhelmingly ASCII, and a history scan
    // runs this per line (up to MAX_HISTORY) on every keystroke — a
    // `to_lowercase()` String per line showed up in profiles. For pure-ASCII
    // text the byte column equals the char column, so no per-match counting
    // pass is needed either.
    if q.is_ascii() && text.is_ascii() {
        let bytes = text.as_bytes();
        let qb = q.as_bytes();
        if qb.is_empty() || bytes.len() < qb.len() {
            return;
        }
        let mut i = 0usize;
        while i + qb.len() <= bytes.len() && out.len() < MAX_FIND_POSITIONS {
            if bytes[i..i + qb.len()]
                .iter()
                .zip(qb)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
            {
                out.push((abs_row, i, q_chars));
                i += qb.len();
            } else {
                i += 1;
            }
        }
        return;
    }
    let lower = text.to_lowercase();
    let mut search_from = 0usize;
    // Running char count of everything before `search_from`. The old code
    // re-counted `lower[..abs_byte].chars()` per match, which is O(matches x
    // line); a long tail of hits on one line (repeated tokens) made the CJK
    // history scan visibly quadratic.
    let mut char_base = 0usize;
    while out.len() < MAX_FIND_POSITIONS {
        let Some(byte_pos) = lower[search_from..].find(q) else { break };
        let abs_byte = search_from + byte_pos;
        let char_start = char_base + lower[search_from..abs_byte].chars().count();
        out.push((abs_row, char_start, q_chars));
        let next = search_from + byte_pos + q.len();
        char_base += lower[search_from..next].chars().count();
        search_from = next;
    }
}

/// XTMODKEYS `CSI > 4 ; n m` (modifyOtherKeys): the level to store. `CSI > 4 m`
/// and `CSI > 4 n` reset it to 0; other resources and malformed sequences
/// return `None`.
fn modify_other_keys_mode(sequence: &[u8]) -> Option<u8> {
    let body = sequence.strip_prefix(b"\x1b[>")?;
    let (&last, params) = body.split_last()?;
    let mut parts = params.split(|&byte| byte == b';');
    if parts.next()? != b"4" {
        return None;
    }
    match last {
        b'm' => match parts.next() {
            None => Some(0),
            Some(value) if !value.is_empty() && value.iter().all(|b| b.is_ascii_digit()) => {
                let value = std::str::from_utf8(value).ok()?.parse::<u8>().ok()?;
                Some(value.min(2))
            }
            _ => None,
        },
        b'n' => Some(0),
        _ => None,
    }
}

/// DECSET/DECRST ?1004 (focus reporting) carried by a completed CSI sequence.
/// Handles combined mode lists (`CSI ? 1 ; 1004 h`) and ignores unrelated
/// sequences. Returns the mode to store, or `None` when this CSI doesn't
/// mention 1004.
fn focus_reporting_mode(sequence: &[u8]) -> Option<bool> {
    let body = sequence.strip_prefix(b"\x1b[?")?;
    let (&last, params) = body.split_last()?;
    let enable = match last {
        b'h' => true,
        b'l' => false,
        _ => return None,
    };
    let mut mentioned = false;
    for part in params.split(|&b| b == b';') {
        if part.is_empty() || !part.iter().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if part == b"1004" {
            mentioned = true;
        }
    }
    mentioned.then_some(enable)
}

impl TermBuffer {
    /// Start or stop this tab's session log to match the global setting and
    /// the session's own override (#265). Starting mid-session seeds the log
    /// with the current screen; stopping closes the file with a footer.
    pub(crate) fn apply_session_log(
        &mut self,
        global_enabled: bool,
        dir: &std::path::Path,
    ) -> std::io::Result<()> {
        let Some(spec) = self.session_log_spec.as_ref() else {
            return Ok(());
        };
        let wanted = spec.mode.resolve(global_enabled);
        if wanted && self.session_log.is_none() {
            let mut log = crate::terminal::SessionLogger::create(dir, &spec.name, &spec.target)?;
            tracing::info!("session log: recording to {}", log.path().display());
            log.write_screen_snapshot(&self.screen_text_to_cursor());
            self.session_log = Some(log);
        } else if !wanted {
            self.session_log = None;
        }
        Ok(())
    }

    /// Path of the file this tab is recording to, if any (#535).
    pub(crate) fn session_log_path(&self) -> Option<std::path::PathBuf> {
        self.session_log.as_ref().map(|log| log.path().to_path_buf())
    }

    /// Name the tab menu proposes for a manual log: `<name>_<timestamp>.log`.
    pub(crate) fn default_session_log_file_name(&self) -> Option<String> {
        let spec = self.session_log_spec.as_ref()?;
        Some(format!(
            "{}.log",
            crate::terminal::default_log_stem(&spec.name, chrono::Local::now())
        ))
    }

    /// Start recording into `path`, chosen from the tab menu (#535). Any log
    /// already open is closed first. The tab's mode becomes "on" for the rest
    /// of its life, so a later change to the global setting doesn't stop it.
    pub(crate) fn start_session_log_at(&mut self, path: &std::path::Path) -> std::io::Result<()> {
        let Some(spec) = self.session_log_spec.as_mut() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "this tab has no terminal output to record",
            ));
        };
        let mut log = crate::terminal::SessionLogger::create_at(path, &spec.name, &spec.target)?;
        spec.mode = crate::config::SessionLogMode::On;
        self.session_log = None; // closes a previous file with its footer
        log.write_screen_snapshot(&self.screen_text_to_cursor());
        self.session_log = Some(log);
        Ok(())
    }

    /// Stop recording from the tab menu (#535); returns the closed file.
    /// The tab's mode becomes "off" so the global setting won't restart it.
    pub(crate) fn stop_session_log(&mut self) -> Option<std::path::PathBuf> {
        if let Some(spec) = self.session_log_spec.as_mut() {
            spec.mode = crate::config::SessionLogMode::Off;
        }
        let path = self.session_log_path();
        self.session_log = None;
        path
    }

    /// Screen rows down to the cursor row, the cursor row cut at the cursor
    /// (padded with spaces up to it), for seeding a mid-session log.
    fn screen_text_to_cursor(&self) -> String {
        let screen = self.parser.screen();
        let (cursor_row, cursor_col) = screen.cursor_position();
        let (_, cols) = screen.dims();
        let mut text = String::new();
        for row in screen.rows(0, cols).take(cursor_row as usize) {
            text.push_str(&row);
            text.push('\n');
        }
        let current = screen
            .rows(0, cursor_col)
            .nth(cursor_row as usize)
            .unwrap_or_default();
        let pad = (cursor_col as usize).saturating_sub(current.chars().count());
        text.push_str(&current);
        text.extend(std::iter::repeat(' ').take(pad));
        text
    }

    /// Release all retained terminal output and recreate the parser at the
    /// current size. This is used when the user explicitly clears the
    /// terminal, or reconnects into what is effectively a brand new session,
    /// so a dead tab does not keep a large scrollback allocation alive until
    /// it is closed. Both of those cases *want* a blank screen. A plain
    /// disconnect keeps the history instead — see #f654b61.
    pub(crate) fn release_scrollback(&mut self) {
        let (rows, cols) = self.parser.screen().dims();
        self.parser = crate::terminal::vt_parser(rows, cols, 5000);
        self.reset_light_state();
    }

    /// Like `release_scrollback`, but keeps the live screen grid and the full
    /// scrollback history intact instead of recreating the parser. Used when
    /// a tab is closed (#f654b61 / #451): a plain disconnect now retains the
    /// history so the user can review what happened before the drop, and the
    /// live screen itself is already bounded by rows×cols, so keeping it
    /// costs nothing.
    pub(crate) fn release_history_keep_screen(&mut self) {
        self.reset_light_state();
    }

    /// Drop the oldest scrollback lines beyond `cap`, keeping the newest. A
    /// disconnected tab is trimmed to this bound so a long session's full
    /// scrollback (up to MAX_HISTORY, ~20 MB of spans) is released while the
    /// tab stays open for review. Rows shift when history is dropped, so the
    /// history-mode search index (absolute rows) must be invalidated.
    pub(crate) fn trim_history(&mut self, cap: usize) {
        if self.history.len() > cap {
            let drop = self.history.len() - cap;
            for _ in 0..drop {
                self.history.pop_front();
            }
            // find_positions are absolute (history, row) offsets that shift
            // when the front of the deque is dropped.
            self.find_positions.clear();
            self.find_active = -1;
            self.find_dirty = true;
            // The view offset is also an absolute history index: a user
            // scrolled far back would otherwise point past the new front.
            self.view_offset = self.view_offset.min(self.history.len());
        }
    }

    /// Shared bookkeeping reset between the two variants above: everything
    /// except the decision of whether to also recreate `self.parser`.
    fn reset_light_state(&mut self) {
        self.find_query.clear();
        self.find_positions.clear();
        self.find_active = -1;
        self.find_dirty = false;
        // A fresh screen has no running command and no output pressure; the
        // next OSC 133 / pump cycle re-sets both.
        self.command_running = false;
        self.backpressure = false;
        self.find_cursor = None;
        self.history = std::collections::VecDeque::new();
        self.prev = Vec::new();
        self.view_offset = 0;
        self.sel_anchor = None;
        self.sel_focus = None;
        self.sel_ranges.clear();
        self.displayed_text = Vec::new();
        self.action_links = Vec::new();
        self.csi_state = CsiState::Normal;
        self.csi_pending = Vec::new();
        self.raw = std::collections::VecDeque::new();
        self.charset = crate::terminal::CharsetTracker::default();
        self.mouse_tracked = false;
        self.focus_reporting = false;
    }

    // ---- Absolute-coordinate selection helpers (#18 follow-up) -------------
    //
    // The "combined" buffer is `history` (oldest first) followed by the live
    // screen rows.  A visible window of `rows` rows looks at a slice of it whose
    // top index depends on whether we're at the live bottom or scrolled up.

    /// Live screen rows plus the count of non-blank ones at the top.
    fn live_rows(&self) -> (Vec<Line>, usize) {
        let s = self.parser.screen();
        let (rows, cols) = s.dims();
        let live: Vec<Line> = (0..rows).map(|r| build_row(s, r, cols)).collect();
        let used = live
            .iter()
            .rposition(|(_, runs, _)| !runs.is_empty())
            .map(|i| i + 1)
            .unwrap_or(0);
        (live, used)
    }

    /// `n` rows were evicted from the front of a full `history`, so every
    /// absolute combined-row index now points `n` rows further on. The
    /// scrolled view stays anchored through `view_offset`; move the selection
    /// and the find cursor the same way so they stay on the text the user
    /// picked. Without this, selecting while a log flood filled the scrollback
    /// slid the selection down by one row per new line and selected far more
    /// than was dragged over. A point whose row was evicted clamps to the top.
    fn shift_marks_after_eviction(&mut self, n: usize) {
        let shift = |(row, col): (usize, u16)| match row.checked_sub(n) {
            Some(row) => (row, col),
            None => (0, 0),
        };
        self.sel_anchor = self.sel_anchor.map(shift);
        self.sel_focus = self.sel_focus.map(shift);
        self.sel_ranges.retain(|&(a, f)| a.0 >= n || f.0 >= n);
        for (a, f) in &mut self.sel_ranges {
            *a = shift(*a);
            *f = shift(*f);
        }
        self.find_cursor = self
            .find_cursor
            .and_then(|(row, idx)| row.checked_sub(n).map(|row| (row, idx)));
    }

    /// Absolute combined-row index of the top visible row for the current view.
    fn view_top_abs(&self, _live_used: usize) -> usize {
        let rows = self.parser.screen().dims().0 as usize;
        let hist_len = self.history.len();
        if self.view_offset == 0 {
            // Live view: visible row 0 is live screen row 0 = combined[hist_len].
            hist_len
        } else {
            // Include the screen's full row count (trailing blanks too) so this
            // mapping matches render()'s scroll window — keeping the live and
            // scrolled views continuous after a shrink/grow (#119-followup).
            let combined_len = hist_len + rows;
            combined_len.saturating_sub(rows + self.view_offset)
        }
    }

    /// Map a visible row (0..rows) to its absolute combined-row index.
    pub(crate) fn vis_to_abs(&self, vis_row: u16) -> usize {
        self.view_top_abs(0) + vis_row as usize
    }

    /// Highlight rectangles for the current selection, clipped to the visible
    /// window of the current view.
    pub(crate) fn selection_rects_visible(&self, cols: u16) -> Vec<TermMatch> {
        let ranges = if self.sel_ranges.is_empty() {
            match (self.sel_anchor, self.sel_focus) {
                (Some(anchor), Some(focus)) => vec![(anchor, focus)],
                _ => Vec::new(),
            }
        } else {
            self.sel_ranges.clone()
        };
        if ranges.is_empty() {
            return Vec::new();
        }
        let (_, live_used) = self.live_rows();
        let top = self.view_top_abs(live_used);
        let rows = self.parser.screen().dims().0;
        let mut out = Vec::new();
        for ((ar, ac), (fr, fc)) in ranges {
            let (lo_r, lo_c, hi_r, hi_c) = if (ar, ac) <= (fr, fc) {
                (ar, ac, fr, fc)
            } else {
                (fr, fc, ar, ac)
            };
            if (lo_r, lo_c) == (hi_r, hi_c) {
                continue;
            }
            for vis in 0..rows {
                let abs = top + vis as usize;
                if abs < lo_r || abs > hi_r {
                    continue;
                }
                let (c0, c1) = if abs == lo_r && abs == hi_r {
                    (lo_c.min(hi_c), lo_c.max(hi_c))
                } else if abs == lo_r {
                    (lo_c, cols.saturating_sub(1))
                } else if abs == hi_r {
                    (0, hi_c)
                } else {
                    (0, cols.saturating_sub(1))
                };
                out.push(TermMatch {
                    row: vis as i32,
                    col: c0 as i32,
                    len: (c1.saturating_sub(c0) + 1) as i32,
                });
            }
        }
        out
    }

    /// If the current find query is outside the visible window, jump to the
    /// first matching row in scrollback/live content so old serial output can be
    /// found without manually scrolling back first (#233).
    pub(crate) fn scroll_to_first_find_match(&mut self, query: &str) -> bool {
        if query.is_empty() || self.parser.screen().alternate_screen() {
            return false;
        }
        let q = query.to_lowercase();
        let (live, _) = self.live_rows();
        let rows = self.parser.screen().dims().0 as usize;
        let hist_len = self.history.len();
        let combined_len = hist_len + live.len();
        let Some(match_idx) = self
            .history
            .iter()
            .map(HistLine::plain)
            .chain(live.iter().map(|line| line.0.as_str()))
            .position(|line| line.to_lowercase().contains(&q))
        else {
            return false;
        };
        let top = match_idx.min(combined_len.saturating_sub(rows));
        let new_offset = combined_len.saturating_sub(rows + top);
        if self.view_offset == new_offset {
            return false;
        }
        self.view_offset = new_offset;
        true
    }

    /// Recompute every match of `find_query` across scrollback + live rows for
    /// history-mode search. Stores (absolute row, char start, char len) and
    /// resets the active index to the first match. No-op on the alt screen.
    pub(crate) fn recompute_find_positions(&mut self) {
        self.find_positions.clear();
        self.find_active = -1;
        self.find_dirty = false;
        if self.find_query.is_empty() || self.parser.screen().alternate_screen() {
            return;
        }
        let q = self.find_query.to_lowercase();
        let q_chars = q.chars().count();
        if q_chars == 0 {
            return;
        }
        // history rows occupy absolute indices [0, hist_len).
        for (abs, line) in self.history.iter().enumerate() {
            collect_ci_matches(line.plain(), &q, abs, q_chars, &mut self.find_positions);
        }
        // live screen rows follow the history.
        let (live, _) = self.live_rows();
        let base = self.history.len();
        for (r, line) in live.iter().enumerate() {
            collect_ci_matches(&line.0, &q, base + r, q_chars, &mut self.find_positions);
        }
        if !self.find_positions.is_empty() {
            self.find_active = 0;
        }
    }

    /// Move the active match by `dir` (+1 next / -1 prev) and scroll it into
    /// view. Returns true when the view changed.
    pub(crate) fn find_goto(&mut self, dir: i32) -> bool {
        if self.find_dirty {
            // Output, eviction or a reflow shifted the absolute rows since the
            // last scan: re-scan and land on the first match rather than
            // advance from an index that no longer means anything. The scan is
            // deliberately lazy (here, on a user action) — not per render —
            // so sustained output doesn't re-read the whole scrollback.
            self.recompute_find_positions();
            if self.find_positions.is_empty() {
                return false;
            }
            let (abs_row, _, _) = self.find_positions[0];
            return self.scroll_to_abs_row(abs_row);
        }
        let total = self.find_positions.len();
        if total == 0 {
            return false;
        }
        let cur = self.find_active.max(0) as usize;
        let next = if dir > 0 {
            (cur + 1) % total
        } else {
            (cur + total - 1) % total
        };
        self.find_active = next as i32;
        let (abs_row, _, _) = self.find_positions[next];
        self.scroll_to_abs_row(abs_row)
    }

    /// Scroll so `abs_row` sits near the vertical centre of the viewport.
    pub(crate) fn scroll_to_abs_row(&mut self, abs_row: usize) -> bool {
        let rows = self.parser.screen().dims().0 as usize;
        let combined_len = self.history.len() + rows;
        if combined_len <= rows {
            let changed = self.view_offset != 0;
            self.view_offset = 0;
            return changed;
        }
        let max_top = combined_len - rows;
        let top = abs_row.saturating_sub(rows / 2).min(max_top);
        let new_offset = combined_len - rows - top;
        if self.view_offset == new_offset {
            return false;
        }
        self.view_offset = new_offset;
        true
    }

    // ---- Find navigation (#535) --------------------------------------------

    /// Every match of `query` as (combined row, char index), in buffer order,
    /// over scrollback + live screen (only the screen on the alternate
    /// screen, whose scrollback can't be scrolled to). Same rule as the
    /// on-screen highlights: ASCII case-insensitive, matches don't overlap.
    pub(crate) fn find_all(&self, query: &str) -> Vec<(usize, usize)> {
        let q: Vec<char> = query.chars().map(|c| c.to_ascii_lowercase()).collect();
        if q.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        if !self.parser.screen().alternate_screen() {
            for (row, line) in self.history.iter().enumerate() {
                out.extend(match_starts(line.plain(), &q).map(|start| (row, start)));
            }
        }
        let hist_len = self.history.len();
        let (live, _) = self.live_rows();
        for (r, line) in live.iter().enumerate() {
            out.extend(match_starts(&line.0, &q).map(|start| (hist_len + r, start)));
        }
        out
    }

    /// Settle on (`dir` 0), or step to the next (1) / previous (-1) match of
    /// `query`, wrapping at either end, and scroll it into view. Returns the
    /// 1-based position and the total (0, 0 when nothing matches).
    pub(crate) fn find_step(&mut self, query: &str, dir: i32) -> (usize, usize) {
        let matches = self.find_all(query);
        if matches.is_empty() {
            self.find_cursor = None;
            return (0, 0);
        }
        let rows = self.parser.screen().dims().0 as usize;
        let (_, live_used) = self.live_rows();
        let top = self.view_top_abs(live_used);
        let bottom = top + rows;
        let last = matches.len() - 1;
        let index = match (dir, self.find_cursor) {
            (0, Some(cursor)) => matches
                .iter()
                .position(|m| *m == cursor)
                .or_else(|| matches.iter().position(|m| m.0 >= top))
                .unwrap_or(0),
            // A new query: the first match on screen, else the next one below.
            (0, None) => matches
                .iter()
                .position(|m| m.0 >= top && m.0 < bottom)
                .or_else(|| matches.iter().position(|m| m.0 >= top))
                .unwrap_or(0),
            (d, Some(cursor)) if d > 0 => matches.iter().position(|m| *m > cursor).unwrap_or(0),
            (_, Some(cursor)) => matches.iter().rposition(|m| *m < cursor).unwrap_or(last),
            (d, None) if d > 0 => matches.iter().position(|m| m.0 >= top).unwrap_or(0),
            (_, None) => matches.iter().rposition(|m| m.0 < bottom).unwrap_or(last),
        };
        let current = matches[index];
        self.find_cursor = Some(current);
        self.scroll_row_into_view(current.0);
        (index + 1, matches.len())
    }

    /// Scroll so combined row `abs` is visible, about a third from the top
    /// when it was off screen. No-op on the alternate screen.
    fn scroll_row_into_view(&mut self, abs: usize) {
        if self.parser.screen().alternate_screen() {
            return;
        }
        let rows = self.parser.screen().dims().0 as usize;
        let (_, live_used) = self.live_rows();
        let top = self.view_top_abs(live_used);
        if abs >= top && abs < top + rows {
            return;
        }
        let combined_len = self.history.len() + rows;
        let new_top = abs
            .saturating_sub(rows / 3)
            .min(combined_len.saturating_sub(rows));
        self.view_offset = combined_len.saturating_sub(rows + new_top);
    }

    /// Highlight rectangle of the current find match if it is on screen.
    pub(crate) fn find_current_rect(&self) -> Option<TermMatch> {
        let (abs, start) = self.find_cursor?;
        let q: Vec<char> = self.find_query.chars().map(|c| c.to_ascii_lowercase()).collect();
        if q.is_empty() {
            return None;
        }
        let rows = self.parser.screen().dims().0 as usize;
        let (live, live_used) = self.live_rows();
        let top = self.view_top_abs(live_used);
        if abs < top || abs >= top + rows {
            return None;
        }
        let hist_len = self.history.len();
        let text = if abs < hist_len {
            self.history.get(abs)?.plain().to_string()
        } else {
            live.into_iter().nth(abs - hist_len)?.0
        };
        let chars: Vec<char> = text.chars().collect();
        // Output may have rewritten the row (or old history was dropped).
        if start + q.len() > chars.len()
            || chars[start..start + q.len()]
                .iter()
                .map(|c| c.to_ascii_lowercase())
                .ne(q.iter().copied())
        {
            return None;
        }
        let prefix = cell_prefix(&chars);
        Some(TermMatch {
            row: (abs - top) as i32,
            col: prefix[start] as i32,
            len: (prefix[start + q.len()] - prefix[start]) as i32,
        })
    }

    /// Extract the selected text from the combined buffer (whole selection,
    /// even the parts currently scrolled out of view).
    pub(crate) fn selection_has_extent(&self) -> bool {
        if self.sel_ranges.is_empty() {
            return matches!(
                (self.sel_anchor, self.sel_focus),
                (Some(anchor), Some(focus)) if anchor != focus
            );
        }
        self.sel_ranges
            .iter()
            .any(|(anchor, focus)| anchor != focus)
    }

    /// `None` requests paste; `Some("")` is still a selection and must not paste.
    pub(crate) fn take_right_click_selection(&mut self) -> Option<String> {
        if !self.selection_has_extent() {
            return None;
        }
        let text = self.extract_selection_text();
        self.sel_anchor = None;
        self.sel_focus = None;
        self.sel_ranges.clear();
        Some(text)
    }

    /// Drop the local drag-selection. Returns true when a selection with
    /// extent existed (so the caller knows to refresh the UI). A zero-area
    /// selection (a plain click) has no extent but still clears its anchor/
    /// focus so a later drag starts from a clean slate (#residual-selection).
    pub(crate) fn clear_selection(&mut self) -> bool {
        let had_extent = self.selection_has_extent();
        self.sel_anchor = None;
        self.sel_focus = None;
        self.sel_ranges.clear();
        had_extent
    }

    pub(crate) fn extract_selection_text(&self) -> String {
        let ranges = if self.sel_ranges.is_empty() {
            match (self.sel_anchor, self.sel_focus) {
                (Some(anchor), Some(focus)) => vec![(anchor, focus)],
                _ => Vec::new(),
            }
        } else {
            self.sel_ranges.clone()
        };
        if ranges.is_empty() {
            return String::new();
        }
        ranges
            .iter()
            .map(|&(anchor, focus)| self.extract_range_text(anchor, focus))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Select the shell-oriented word at a visible grid position and return it.
    /// Paths, host names and flags stay together; whitespace and shell control
    /// punctuation delimit words (#287).
    pub(crate) fn select_word_at(&mut self, row: u16, col: u16) -> Option<String> {
        let line = self.displayed_text.get(row as usize)?;
        let chars: Vec<char> = line.chars().collect();
        let prefix = cell_prefix(&chars);
        let at = char_at_cell_start(&prefix, col as usize);
        let ch = *chars.get(at)?;
        let is_word = |c: char| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '\'' | '"'
                        | '`'
                        | '|'
                        | '&'
                        | ';'
                        | '('
                        | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '<'
                        | '>'
                        | ','
                )
        };
        if !is_word(ch) {
            return None;
        }
        let mut start = at;
        while start > 0 && is_word(chars[start - 1]) {
            start -= 1;
        }
        let mut end = at + 1;
        while end < chars.len() && is_word(chars[end]) {
            end += 1;
        }
        let abs_row = self.vis_to_abs(row);
        let start_col = prefix[start].min(u16::MAX as usize) as u16;
        let end_col = prefix[end].saturating_sub(1).min(u16::MAX as usize) as u16;
        let range = ((abs_row, start_col), (abs_row, end_col));
        self.sel_ranges.clear();
        self.sel_ranges.push(range);
        self.sel_anchor = Some(range.0);
        self.sel_focus = Some(range.1);
        Some(chars[start..end].iter().collect())
    }

    fn extract_range_text(&self, (ar, ac): (usize, u16), (fr, fc): (usize, u16)) -> String {
        let (lo_r, lo_c, hi_r, hi_c) = if (ar, ac) <= (fr, fc) {
            (ar, ac, fr, fc)
        } else {
            (fr, fc, ar, ac)
        };
        let (live, live_used) = self.live_rows();
        let hist_len = self.history.len();
        let combined_len = hist_len + live_used;
        // Clamp into real content so a focus parked on a blank row below the
        // prompt doesn't emit trailing empty lines.
        let hi_r = hi_r.min(combined_len.saturating_sub(1));
        let mut out = String::new();
        for r in lo_r..=hi_r {
            let line: &str = if r < hist_len {
                self.history[r].plain()
            } else if r - hist_len < live.len() {
                &live[r - hist_len].0
            } else {
                ""
            };
            let chars: Vec<char> = line.chars().collect();
            // `c0`/`c1` are GRID COLUMNS (inclusive). The plain text keeps one
            // char per glyph, so wide (CJK) glyphs make char index != column;
            // map columns → char indices via the cell prefix so the copied text
            // doesn't drift by the number of wide glyphs before it (#132).
            let (c0, c1) = if r == lo_r && r == hi_r {
                (lo_c.min(hi_c), lo_c.max(hi_c))
            } else if r == lo_r {
                (lo_c, u16::MAX)
            } else if r == hi_r {
                (0, hi_c)
            } else {
                (0, u16::MAX)
            };
            let prefix = cell_prefix(&chars);
            let start = char_at_cell_start(&prefix, c0 as usize);
            let end = char_after_cell_end(&prefix, c1 as usize);
            let seg: String = if start < end {
                chars[start..end].iter().collect()
            } else {
                String::new()
            };
            out.push_str(seg.trim_end());
            let wrapped = if r < hist_len {
                self.history[r].wrapped
            } else if r - hist_len < live.len() {
                live[r - hist_len].2
            } else {
                false
            };
            if r != hi_r && !wrapped {
                out.push('\n');
            }
        }
        out
    }

    /// A complete OSC sequence sits in `csi_pending`. OSC 52 (clipboard,
    /// #605) is consumed here; every other OSC goes on to the parser.
    fn finish_osc(&mut self, display: &mut Vec<u8>) {
        if self.csi_pending.starts_with(OSC52_PREFIX) {
            if let Some(text) = parse_osc52(&self.csi_pending) {
                self.osc52_clipboard = Some(text);
            }
            self.csi_pending.clear();
        } else {
            display.extend(self.csi_pending.drain(..));
        }
    }

    /// Feed bytes to vt100 and capture scrolled-off lines into history.
    ///
    /// We detect scroll by diffing the screen before/after a `process`, which
    /// can only recover up to one screen of shift per call.  A single large
    /// burst can scroll many screens at once, so we split the input at newline
    /// boundaries into batches of at most ~half a screen of lines and capture
    /// after each — that way no batch ever scrolls more than the diff can see,
    /// and nothing is lost.  (Splitting only on `\n` is safe: VT escape
    /// sequences never contain a newline.)
    /// The returned bytes are terminal-query replies that must be written back
    /// to the PTY immediately (DSR/CPR and primary device attributes, #328).
    pub(crate) fn ingest(&mut self, input: &[u8]) -> Vec<u8> {
        // Log the stream as received, before client-side JSON reformatting,
        // so the transcript matches what the remote actually sent (#265).
        if let Some(log) = self.session_log.as_mut() {
            log.write_output(input);
        }
        let formatted = self
            .json_format_output
            .then(|| crate::terminal::format_json_output(input));
        let input = formatted.as_deref().unwrap_or(input);
        let mut replies = Vec::new();
        let mut display = Vec::with_capacity(input.len());

        for &byte in input {
            match self.csi_state {
                CsiState::Normal => {
                    if byte == 0x1b {
                        self.csi_pending.clear();
                        self.csi_pending.push(byte);
                        self.csi_state = CsiState::Esc;
                    } else if self.vt100_drawing && byte == 0x0e {
                        // SO: shift output to G1 (#376). Swallowed before the
                        // parser, which has no charset support.
                        self.charset.shift_out();
                    } else if self.vt100_drawing && byte == 0x0f {
                        // SI: back to G0.
                        self.charset.shift_in();
                    } else if self.vt100_drawing {
                        // DEC Special Graphics maps 0x60–0x7e (always standalone
                        // ASCII in a UTF-8 stream) to box-drawing Unicode (#376).
                        match self.charset.map(byte) {
                            Some(ch) => {
                                let mut buf = [0u8; 4];
                                display.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                            }
                            None => display.push(byte),
                        }
                    } else {
                        display.push(byte);
                    }
                }
                CsiState::Esc => {
                    if byte == b'[' {
                        self.csi_pending.push(byte);
                        self.csi_state = CsiState::Csi;
                    } else if byte == b']' {
                        // OSC: keep buffering so its payload is never
                        // charset-translated while DEC graphics is active.
                        self.csi_pending.push(byte);
                        self.csi_state = CsiState::Osc;
                    } else if matches!(byte, b'(' | b')' | b'*' | b'+') {
                        // SCS designator intro (`ESC ( 0`, …); the final byte
                        // completes it (#376).
                        self.csi_pending.push(byte);
                        self.csi_state = CsiState::Designate(byte);
                    } else {
                        if byte == b'c' {
                            // RIS (`ESC c`, what `reset` sends) restores G0/G1
                            // to US-ASCII, so a TUI that died in line-drawing
                            // mode can't leave the shell drawn as `q x l` (#543).
                            self.charset = crate::terminal::CharsetTracker::default();
                            // RIS also turns every private mode off.
                            self.focus_reporting = false;
                            self.modify_other_keys = 0;
                        }
                        display.extend(self.csi_pending.drain(..));
                        if byte == 0x1b {
                            self.csi_pending.push(byte);
                        } else {
                            display.push(byte);
                            self.csi_state = CsiState::Normal;
                        }
                    }
                }
                CsiState::Designate(set) => {
                    if byte == 0x1b {
                        // Malformed: a new escape interrupts the designator.
                        // Pass the buffered bytes through and start over.
                        display.extend(self.csi_pending.drain(..));
                        self.csi_pending.push(byte);
                        self.csi_state = CsiState::Esc;
                    } else {
                        self.csi_pending.push(byte);
                        if self.vt100_drawing {
                            self.charset.designate(set, byte);
                        }
                        display.extend(self.csi_pending.drain(..));
                        self.csi_state = CsiState::Normal;
                    }
                }
                CsiState::Osc => {
                    self.csi_pending.push(byte);
                    if byte == 0x07 {
                        self.finish_osc(&mut display);
                        self.csi_state = CsiState::Normal;
                    } else if byte == 0x1b {
                        self.csi_state = CsiState::OscEsc;
                    } else if self.csi_pending.len() > osc_buffer_limit(&self.csi_pending) {
                        // Malformed/unbounded OSC: stop buffering, same escape
                        // hatch as the CSI arm below. The parser ignores the
                        // rest, so an oversized OSC 52 simply does nothing.
                        display.extend(self.csi_pending.drain(..));
                        self.csi_state = CsiState::Normal;
                    }
                }
                CsiState::OscEsc => {
                    self.csi_pending.push(byte);
                    if byte == b'\\' {
                        // ST terminator.
                        self.finish_osc(&mut display);
                        self.csi_state = CsiState::Normal;
                    } else {
                        self.csi_state = CsiState::Osc;
                    }
                }
                CsiState::Csi => {
                    self.csi_pending.push(byte);
                    if (0x40..=0x7e).contains(&byte) {
                        if let Some(enabled) = focus_reporting_mode(&self.csi_pending) {
                            self.focus_reporting = enabled;
                        }
                        if let Some(level) = modify_other_keys_mode(&self.csi_pending) {
                            self.modify_other_keys = level;
                        }
                        if let Some(kind) = terminal_query(&self.csi_pending) {
                            self.ingest_display_bytes(&display);
                            display.clear();
                            match kind {
                                TerminalQuery::Status => replies.extend_from_slice(b"\x1b[0n"),
                                TerminalQuery::CursorPosition { private } => {
                                    let (row, col) = self.parser.screen().cursor_position();
                                    let response = if private {
                                        format!("\x1b[?{};{}R", row + 1, col + 1)
                                    } else {
                                        format!("\x1b[{};{}R", row + 1, col + 1)
                                    };
                                    replies.extend_from_slice(response.as_bytes());
                                }
                                // Identify only as a VT100 with the advanced
                                // video option; do not claim unsupported features.
                                TerminalQuery::PrimaryDeviceAttributes => {
                                    replies.extend_from_slice(b"\x1b[?1;2c")
                                }
                                TerminalQuery::ModifyOtherKeys => {
                                    replies.extend_from_slice(
                                        format!("\x1b[>4;{}m", self.modify_other_keys).as_bytes(),
                                    );
                                }
                            }
                        } else {
                            // Rewrite HVP (`CSI … f`) to CUP (`CSI … H`) because
                            // vt100 implements only the latter.
                            if byte == b'f' {
                                if let Some(final_byte) = self.csi_pending.last_mut() {
                                    *final_byte = b'H';
                                }
                            }
                            display.extend(self.csi_pending.drain(..));
                        }
                        self.csi_pending.clear();
                        self.csi_state = CsiState::Normal;
                    } else if self.csi_pending.len() > 64 {
                        // Malformed/unbounded CSI: stop buffering and let vt100
                        // handle the bytes as ordinary terminal input.
                        display.extend(self.csi_pending.drain(..));
                        self.csi_state = CsiState::Normal;
                    }
                }
            }
        }

        self.ingest_display_bytes(&display);
        replies
    }

    /// Process locally generated terminal state without logging it as remote output
    /// or running remote stream preprocessing (`csi_state`, charset, JSON formatting).
    pub(crate) fn ingest_local(&mut self, input: &[u8]) {
        self.ingest_display_bytes(input);
    }

    fn ingest_display_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // CSI 3 J means "erase saved lines", and CSI 2 J ("erase display") is
        // what `clear` and Ctrl+L send when the terminfo has no E3 capability.
        // Both mean the pre-erase scrollback is gone. The vt100 crate clears its
        // own scrollback, but MeatShell maintains a separate rendered history and
        // a raw replay stream for resize reflow. Drop both sides of that history,
        // including when the CSI sequence was split across SSH reads (#319).
        //
        // Only the new bytes (plus a short tail from `self.raw`, for a sequence
        // split across SSH reads) can contain a new erase or alt-screen toggle.
        // Scanning the whole retained stream instead cost a 2 MiB memmove + scan
        // per chunk, which dominated ingest during log floods.
        let carry = self.raw.len().min(15);
        let window_start = self.raw.len() - carry;
        let start_alt = self.parser.screen().alternate_screen();
        let erase_saved_through = {
            let mut probe = Vec::with_capacity(carry + bytes.len());
            probe.extend(self.raw.range(window_start..).copied());
            probe.extend_from_slice(bytes);
            last_normal_screen_erase(&probe, carry, start_alt).map(|end| window_start + end)
        };
        // Retain the (post-rewrite) stream, capped, so a resize can replay it at
        // the new width and reflow already-printed output (#169).
        self.raw.extend(bytes.iter().copied());
        // Only erases that occurred on the normal screen trim the replay stream:
        // entering (`?1049h ... CSI 2J`), repainting, or leaving (`CSI 2J ... ?1049l`)
        // an alt-screen program like Vim/tmux must preserve both `raw` and `history`.
        if let Some(end) = erase_saved_through {
            self.raw.drain(..end);
        }
        self.cap_raw();
        self.feed_batched(bytes);
        // Only clear MeatShell's scrollback history when an erase actually ran
        // on the normal screen (`clear` / Ctrl+L). When Vim exits it often emits
        // `CSI 2J` (clearing its own alt screen) followed by `CSI ?1049l` in the
        // same read; checking only the post-feed `alternate_screen()` state used
        // to misclassify that teardown as a normal-screen clear and wipe the
        // pre-Vim scrollback. (A plain disconnect has no erase and keeps its
        // history — see `release_history_keep_screen`, #451.)
        if erase_saved_through.is_some() {
            // Erasing the scrollback is evicting every history row at once:
            // move the selection with the live screen instead of dropping it.
            // Ink-based CLIs (Grok CLI, Gemini CLI…) send `CSI 2J CSI 3J CSI H`
            // on every re-render once their output outgrows the window — a
            // spinner does that several times a second — so clearing here made
            // their output impossible to select (#560). A selection that lay
            // only in the erased history still goes away.
            let erased = self.history.len();
            let on_screen = |point: Option<(usize, u16)>| point.is_some_and(|(row, _)| row >= erased);
            let keep = on_screen(self.sel_anchor)
                || on_screen(self.sel_focus)
                || self.sel_ranges.iter().any(|&(a, f)| a.0 >= erased || f.0 >= erased);
            if keep {
                self.shift_marks_after_eviction(erased);
            } else {
                self.sel_anchor = None;
                self.sel_focus = None;
                self.sel_ranges.clear();
                self.find_cursor = None;
            }
            self.history.clear();
            self.prev.clear();
            self.view_offset = 0;
            // Stored positions are absolute scrollback rows: with the history
            // gone they point at lines that no longer exist, so the index is
            // dropped too (a stale count would show on screen for one frame).
            self.find_positions.clear();
            self.find_active = -1;
            self.find_dirty = true;
        }
    }

    /// Feed a (already HVP-rewritten) byte slice to vt100 in bounded batches,
    /// capturing scrolled-off lines into history after each (see the `ingest`
    /// doc comment). Besides newlines, bound the approximate display width:
    /// one very long physical line can wrap through many screens without ever
    /// containing `\n` (#385). Does NOT touch `self.raw`, so it is reused by
    /// both live ingest and resize-reflow replay.
    fn feed_batched(&mut self, bytes: &[u8]) {
        let (rows, cols) = self.parser.screen().dims();
        let rows = rows as usize;
        let batch_lines = (rows / 2).max(1);
        let cell_budget = batch_lines.saturating_mul(cols as usize).max(1);
        let mut start = 0usize;
        let mut nl = 0usize;
        let mut cells = 0usize;
        for i in 0..bytes.len() {
            if bytes[i] == b'\n' {
                nl += 1;
            } else if bytes[i] == b'\t' {
                // A tab can advance up to eight terminal cells.
                cells = cells.saturating_add(8);
            } else if bytes[i] >= 0x20 && bytes[i] & 0xc0 != 0x80 {
                // Count ASCII and UTF-8 leading bytes. Wide Unicode occupies at
                // most two cells, and the half-screen budget leaves that margin.
                cells = cells.saturating_add(1);
            }
            if nl >= batch_lines || cells >= cell_budget {
                self.ingest_chunk(&bytes[start..=i]);
                start = i + 1;
                nl = 0;
                cells = 0;
            }
        }
        if start < bytes.len() {
            self.ingest_chunk(&bytes[start..]);
        }
    }

    /// Trim the retained stream to `RAW_CAP`, dropping from the front up to the
    /// next line boundary so a replay never starts mid-escape / mid-wrapped-line.
    fn cap_raw(&mut self) {
        if self.raw.len() <= RAW_CAP {
            return;
        }
        let overflow = self.raw.len() - RAW_CAP;
        self.raw.drain(0..overflow);
        while let Some(&b) = self.raw.front() {
            self.raw.pop_front();
            if b == b'\n' {
                break;
            }
        }
    }

    /// Resize-reflow (#169): rebuild the screen + scrollback at a new width by
    /// replaying the retained byte stream through a fresh parser. vt100 itself
    /// can't reflow (`set_size` just truncates/pads each row), and we only keep
    /// rendered grid rows in `history`, so replaying the raw stream is what lets
    /// long lines rewrap to the new width like FinalShell. Used only on the normal
    /// screen — alt-screen programs (tmux/vim) get a SIGWINCH redraw from the
    /// remote instead.
    pub(crate) fn reflow(&mut self, new_rows: u16, new_cols: u16) {
        let stream: Vec<u8> = self.raw.iter().copied().collect();
        self.parser = crate::terminal::vt_parser(new_rows, new_cols, 5000);
        self.history.clear();
        self.prev.clear();
        self.view_offset = 0;
        // Scrollback line count changes, so absolute selection coords no longer map.
        self.sel_anchor = None;
        self.sel_focus = None;
        self.sel_ranges.clear();
        // Same for history-mode search: every absolute row may have moved.
        self.find_dirty = true;
        self.feed_batched(&stream);
        // Replaying retained output from a smaller window can reinstate a stale
        // DECSTBM scroll region (e.g. `\x1b[1;24r` emitted by ncurses/vim/apt
        // when the terminal was 24 rows tall). If the cursor later lands on the
        // bottom row below that stale margin, LF becomes a no-op and every new
        // line overwrites the same row until Ctrl+L. Reset the scroll region to
        // the full new height while keeping the cursor where replay left it.
        let (cur_row, cur_col) = self.parser.screen().cursor_position();
        let reset = format!("\x1b[r\x1b[{};{}H", cur_row + 1, cur_col + 1);
        self.parser.process(reset.as_bytes());
    }

    /// Refresh the cached `mouse_tracked` flag from the parser's current mouse
    /// protocol state (the remote app enables it with e.g. `\x1b[?1000h` /
    /// `\x1b[?1002h`).  Kept as a cached bool so the UI hot path doesn't need
    /// to lock the parser to decide how a click behaves.
    fn sync_mouse_tracked(&mut self) {
        self.mouse_tracked =
            self.parser.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None;
    }

    /// Bump and return this buffer's reflow generation. Scheduled off-thread
    /// replays only land while the buffer still carries the generation they
    /// were scheduled under, so a newer resize invalidates them.
    pub(crate) fn bump_reflow_gen(&mut self) -> u64 {
        self.reflow_gen = self.reflow_gen.wrapping_add(1);
        self.reflow_gen
    }

    /// Off-thread copy for a reflow replay job. `raw` is the only state the
    /// replay semantics depend on (`reflow` replays it through a fresh
    /// parser, exactly like the synchronous path); everything else is
    /// defaulted so the snapshot stays cheap and is `Send` (no session-log
    /// handle crosses the thread).
    pub(crate) fn reflow_snapshot(&self) -> Self {
        let (rows, cols) = self.parser.screen().dims();
        Self {
            parser: crate::terminal::vt_parser(rows, cols, 5000),
            find_query: String::new(),
            find_positions: Vec::new(),
            find_active: -1,
            find_dirty: true,
            search_history_mode: false,
            command_running: false,
            backpressure: false,
            find_cursor: None,
            is_dark: false,
            output_highlight: crate::terminal::OutputHighlightPreset::Off,
            custom_highlight_rules: Vec::new(),
            json_format_output: false,
            vt100_drawing: false,
            charset: crate::terminal::CharsetTracker::default(),
            interactive_echo_until: std::time::Instant::now(),
            sel_anchor: None,
            sel_focus: None,
            sel_ranges: Vec::new(),
            mouse_tracked: false,
            focus_reporting: false,
            modify_other_keys: 0,
            key_caps: crate::terminal::xterm_key_caps(),
            history: VecDeque::new(),
            prev: Vec::new(),
            view_offset: 0,
            scroll_accum: 0.0,
            displayed_text: Vec::new(),
            action_links: Vec::new(),
            action_link_flags: crate::terminal::ActionLinkFlags::default(),
            csi_state: CsiState::Normal,
            csi_pending: Vec::new(),
            osc52_clipboard: None,
            raw: self.raw.clone(),
            session_log: None,
            session_log_spec: None,
            reflow_gen: 0,
        }
    }

    /// Move one finished reflow replay's results into the live buffer. Only
    /// the fields `reflow` rebuilds move across: the replayed parser +
    /// history, the scroll-detection snapshot, and the state the replay
    /// invalidates (selection, view offset, find positions, mouse tracking).
    /// The replay buffer is consumed — its scrollback can hold 100k lines, so
    /// this must not clone.
    pub(crate) fn transplant_reflow(&mut self, replayed: Self) {
        self.parser = replayed.parser;
        self.history = replayed.history;
        self.prev = replayed.prev;
        self.view_offset = replayed.view_offset;
        self.sel_anchor = replayed.sel_anchor;
        self.sel_focus = replayed.sel_focus;
        self.sel_ranges = replayed.sel_ranges;
        self.find_dirty = replayed.find_dirty;
        self.mouse_tracked = replayed.mouse_tracked;
    }

    /// Process one bounded batch and capture any lines that scrolled off the top
    /// (skipped for alt-screen programs like vim/nano).
    fn ingest_chunk(&mut self, bytes: &[u8]) {
        // Detect full-screen-clear sequences *before* processing so we can
        // suppress history for programs that redraw without alt-screen (e.g.
        // btop configured with `alt-screen = false`).
        // We look for \033[H (cursor-home) and \033[2J / \033[J (erase display)
        // as indicators that the program is doing a full-screen refresh.
        let has_cursor_home = bytes.windows(3).any(|w| w == b"\x1b[H");
        let has_erase_display =
            bytes.windows(4).any(|w| w == b"\x1b[2J") || bytes.windows(3).any(|w| w == b"\x1b[J");
        let is_fullscreen_refresh = has_cursor_home && has_erase_display;

        self.parser.process(bytes);
        self.sync_mouse_tracked();
        let (is_alt, rows, cols) = {
            let s = self.parser.screen();
            let (r, c) = s.dims();
            (s.alternate_screen(), r, c)
        };
        if !is_alt && self.parser.screen().scrollback_len() > 0 {
            // MeatShell keeps its own `history` (filled by `detect_scroll`
            // below), so vt100's copy of rows that scrolled off the normal
            // screen is redundant. vt100 0.18's `set_size` also pulls rows
            // back out of that scrollback when the screen grows: if it held
            // rows we already moved into `history`, growing the window inside
            // tmux/vim would show them twice after leaving the alt screen.
            // Keeping it empty here means a resize only round-trips the rows
            // the resize itself pushed out (#544).
            self.parser.screen_mut().clear_scrollback();
        }
        if is_alt {
            // Snap to live view whenever we're on the alt screen — this
            // prevents old history (accumulated before alt-screen was entered)
            // from mixing with the full-screen program's output after a scroll.
            self.view_offset = 0;
            self.prev.clear();
            return;
        }
        if is_fullscreen_refresh {
            // Non-alt-screen full-screen refresh (btop, htop with alt disabled…).
            // Don't capture lines into history; they'd mix with the next frame.
            self.view_offset = 0;
            self.prev.clear();
            return;
        }
        let curr: Vec<Line> = {
            let s = self.parser.screen();
            (0..rows).map(|r| build_row(s, r, cols)).collect()
        };
        if !self.prev.is_empty() {
            let k = detect_scroll(&self.prev, &curr);
            for line in self.prev.iter().take(k) {
                self.history.push_back(HistLine::from(line));
            }
            let mut evicted = 0usize;
            while self.history.len() > MAX_HISTORY {
                self.history.pop_front();
                evicted += 1;
            }
            if evicted > 0 {
                self.shift_marks_after_eviction(evicted);
            }
            // Captured rows shift the live-area absolute indices of any stored
            // match (and eviction shifts every index): history-mode positions
            // go stale, re-scanned lazily on the next navigation.
            if k > 0 {
                self.find_dirty = true;
            }
            // `view_offset` is measured backwards from the live bottom.  If
            // output scrolls while the user is reading history, keeping the
            // same offset would move their viewport forward by `k` rows. Move
            // the offset back by the number of newly captured rows instead so
            // the content under the scrollbar stays anchored (#306). At the
            // live bottom (`0`) output-following remains unchanged.
            if self.view_offset > 0 && k > 0 {
                self.view_offset = self.view_offset.saturating_add(k).min(self.history.len());
            }
        }
        self.prev = curr;
    }

    /// Render the terminal grid for the current scrollback `view_offset`
    /// (0 = live).  Caches the displayed plain text for find/selection.
    pub(crate) fn render(&mut self) -> BuiltScreen {
        let (is_alt, rows, cols, cur_row, cur_col, caret) = {
            let s = self.parser.screen();
            let (r, c) = s.dims();
            let (cr, cc) = s.cursor_position();
            // DECTCEM (`CSI ? 25 l`): full-screen programs that repaint the whole
            // grid hide the caret and never restore it, so honouring it is what
            // keeps a blinking block from sitting wherever their first frame
            // happened to leave the VT cursor.
            (s.alternate_screen(), r, c, cr, cc, !s.hide_cursor())
        };

        // --- Live view (also alt-screen): render the current grid -----------
        if is_alt || self.view_offset == 0 {
            let mut spans = Vec::new();
            let mut displayed = Vec::with_capacity(rows as usize);
            let mut last_content = 0i32;
            let s = self.parser.screen();
            for r in 0..rows {
                let (plain, runs, _wrapped) = build_row(s, r, cols);
                let runs = if is_alt {
                    runs
                } else {
                    highlight_plain_output(
                        runs,
                        self.output_highlight,
                        &self.custom_highlight_rules,
                    )
                };
                if !runs.is_empty() {
                    last_content = r as i32;
                }
                for hs in runs {
                    spans.extend(render_term_span(&hs, r as i32, self.is_dark));
                }
                displayed.push(plain.trim_end().to_string());
            }
            self.displayed_text = displayed;
            // Action links are suppressed on the alternate screen (TUI apps own
            // the grid and their own mouse/keyboard handling).
            self.action_links = if is_alt {
                Vec::new()
            } else {
                scan_action_links(&self.displayed_text, &self.action_link_flags)
            };
            let rows_used = if is_alt {
                rows as i32
            } else {
                last_content + 1
            };
            return BuiltScreen {
                spans,
                cursor_row: cur_row as i32,
                cursor_col: cur_col as i32,
                cursor_visible: caret,
                rows_used,
                is_alt,
                mouse_tracked: self.mouse_tracked,
                scroll_max: if is_alt { 0 } else { self.history.len() as i32 },
                scroll_offset: 0,
            };
        }

        // --- Scrolled view: window into history ++ live content -------------
        let live: Vec<Line> = {
            let s = self.parser.screen();
            (0..rows).map(|r| build_row(s, r, cols)).collect()
        };
        let hist_len = self.history.len();
        // Include the screen's trailing blank rows in the scroll range so this
        // scrolled view stays continuous with the live view (view_offset 0).
        // Trimming to only the used rows made the two views misalign after a
        // shrink-then-grow (dragging the SFTP panel over the terminal and back),
        // so scrolling back jumped at the bottom instead of moving line-by-line
        // (#119-followup).
        let combined_len = hist_len + live.len();
        let win = rows as usize;
        let start = combined_len.saturating_sub(win + self.view_offset);
        let end = (start + win).min(combined_len);

        let mut spans = Vec::new();
        let mut displayed = Vec::with_capacity(win);
        for (d, idx) in (start..end).enumerate() {
            let (plain, runs) = if idx < hist_len {
                let line = &self.history[idx];
                (line.plain(), line.spans())
            } else {
                let line = &live[idx - hist_len];
                (line.0.as_str(), line.1.clone())
            };
            let runs =
                highlight_plain_output(runs, self.output_highlight, &self.custom_highlight_rules);
            for hs in &runs {
                spans.extend(render_term_span(hs, d as i32, self.is_dark));
            }
            displayed.push(plain.trim_end().to_string());
        }
        while displayed.len() < win {
            displayed.push(String::new());
        }
        self.displayed_text = displayed;
        self.action_links = scan_action_links(&self.displayed_text, &self.action_link_flags);
        BuiltScreen {
            spans,
            cursor_row: -1, // hide the live cursor while viewing history
            cursor_col: 0,
            cursor_visible: false,
            rows_used: win as i32,
            is_alt: false,
            mouse_tracked: self.mouse_tracked,
            scroll_max: self.history.len() as i32,
            scroll_offset: self.view_offset as i32,
        }
    }
}

// ---------------------------------------------------------------------------
// Normal-screen erase detection (alt-screen aware)
// ---------------------------------------------------------------------------

/// Find the end offset (within `probe`) of the last `CSI 2J` or `CSI 3J`
/// sequence that executed on the normal screen.
///
/// Tracks DEC private alt-screen toggles (`?47`, `?1047`, `?1049`, including
/// combined parameter lists like `?1049;2004l`) so erases sent while entering,
/// repainting, or exiting an alt-screen program (e.g. Vim sending `CSI 2J`
/// followed by `CSI ?1049l` in the same chunk) never wipe normal-screen
/// scrollback or its resize-reflow replay stream.
///
/// `carry` is the prefix length copied from `self.raw` to catch sequences split
/// across reads; `start_alt` is the parser's alt-screen state immediately after
/// `probe[..carry]`, so only sequences completing past `carry` are evaluated.
fn last_normal_screen_erase(probe: &[u8], carry: usize, start_alt: bool) -> Option<usize> {
    let mut in_alt = start_alt;
    let mut last_erase = None;
    let mut i = 0;
    while i < probe.len() {
        if probe[i] != 0x1b || i + 1 >= probe.len() || probe[i + 1] != b'[' {
            i += 1;
            continue;
        }
        if i + 4 <= probe.len()
            && (probe[i + 2] == b'2' || probe[i + 2] == b'3')
            && probe[i + 3] == b'J'
        {
            let end = i + 4;
            if end > carry && !in_alt {
                last_erase = Some(end);
            }
            i = end;
            continue;
        }
        if i + 2 < probe.len() && probe[i + 2] == b'?' {
            let mut j = i + 3;
            while j < probe.len() && (probe[j].is_ascii_digit() || probe[j] == b';') {
                j += 1;
            }
            if j < probe.len() && (probe[j] == b'h' || probe[j] == b'l') {
                let end = j + 1;
                if end > carry {
                    let params = &probe[i + 3..j];
                    let toggles_alt = params
                        .split(|&b| b == b';')
                        .any(|p| p == b"47" || p == b"1047" || p == b"1049");
                    if toggles_alt {
                        in_alt = probe[j] == b'h';
                    }
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    last_erase
}

// ---------------------------------------------------------------------------
// OSC 52: remote programs setting the local clipboard (#605)
// ---------------------------------------------------------------------------
// `ESC ] 52 ; <selection> ; <base64> (BEL | ESC \\)` is how tmux copy-mode,
// Claude Code, Codex, Neovim and others copy over SSH, where they cannot reach
// the local clipboard any other way. Only writes are honoured: a query
// (`<base64>` = "?") would let any remote program read the clipboard, so it is
// never answered.

const OSC52_PREFIX: &[u8] = b"\x1b]52;";
/// Largest OSC 52 sequence buffered (base64), ~3 MiB of copied text.
pub(crate) const OSC52_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Every other OSC (titles, colours, hyperlinks) stays small.
const OSC_MAX_BYTES: usize = 4096;

fn osc_buffer_limit(pending: &[u8]) -> usize {
    // Only a sequence that is *confirmed* to be an OSC 52 write earns the large
    // budget. `ESC ]` alone must not: a stray `ESC ]` in a binary serial stream
    // (or any OSC that never terminates) is withheld from the screen while it is
    // buffered, so 4 MiB would look like minutes of a dead terminal on a
    // 115200-baud line — 0.8.5's 4 KiB cap recovered in well under a second
    // (#619). A real OSC 52 write confirms its `ESC ] 52 ;` prefix within the
    // first five bytes, so a payload split across reads still gets the budget.
    if pending.starts_with(OSC52_PREFIX) {
        OSC52_MAX_BYTES
    } else {
        OSC_MAX_BYTES
    }
}

/// The text of a complete OSC 52 write, or `None` for queries, clears, and
/// payloads that are not base64-encoded UTF-8.
pub(crate) fn parse_osc52(sequence: &[u8]) -> Option<String> {
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    use base64::Engine as _;
    let body = sequence.strip_prefix(OSC52_PREFIX)?;
    let body = body
        .strip_suffix(b"\x07")
        .or_else(|| body.strip_suffix(b"\x1b\\"))?;
    // `<selection>;` — c (clipboard), p (primary), s, 0-7; all go to the one
    // clipboard this platform has.
    let split = body.iter().position(|&b| b == b';')?;
    let data = &body[split + 1..];
    if data.is_empty() || data == b"?" {
        return None;
    }
    // Some senders drop the padding or wrap long lines.
    let cleaned: Vec<u8> = data.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
    let engine = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    let bytes = engine.decode(cleaned).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod osc52_tests {
    use super::*;

    #[test]
    fn writes_decode_and_queries_are_refused() {
        assert_eq!(parse_osc52(b"\x1b]52;c;aGVsbG8gd29ybGQ=\x07").as_deref(), Some("hello world"));
        // ST terminator, empty selection, no padding, CJK text.
        assert_eq!(parse_osc52(b"\x1b]52;;5L2g5aW9\x1b\\").as_deref(), Some("你好"));
        assert_eq!(parse_osc52(b"\x1b]52;c;aGk\x07").as_deref(), Some("hi"));
        // A query must never be answered; clears and junk are ignored.
        assert_eq!(parse_osc52(b"\x1b]52;c;?\x07"), None);
        assert_eq!(parse_osc52(b"\x1b]52;c;\x07"), None);
        assert_eq!(parse_osc52(b"\x1b]52;c;!!notbase64\x07"), None);
        assert_eq!(parse_osc52(b"\x1b]52;c;//79\x07"), None, "not UTF-8");
    }

    #[test]
    fn only_osc52_gets_the_large_buffer() {
        assert_eq!(osc_buffer_limit(b"\x1b]52;c;AAAA"), OSC52_MAX_BYTES);
        assert_eq!(osc_buffer_limit(b"\x1b]52;"), OSC52_MAX_BYTES);
        assert_eq!(osc_buffer_limit(b"\x1b]0;title"), OSC_MAX_BYTES);
        assert_eq!(osc_buffer_limit(b"\x1b]8;;http"), OSC_MAX_BYTES);
        // An OSC that could still turn out to be OSC 52 gets no large budget:
        // if it never terminates, everything buffered here is missing from the
        // screen, so 4 MiB would look like a dead terminal on a serial line
        // (#619). The confirmed prefix still earns the budget within five bytes.
        assert_eq!(osc_buffer_limit(b"\x1b]5"), OSC_MAX_BYTES);
        assert_eq!(osc_buffer_limit(b"\x1b]"), OSC_MAX_BYTES);
    }
}

#[cfg(test)]
mod reflow_job_tests {
    use super::*;

    fn fresh(rows: u16, cols: u16) -> TermBuffer {
        TermBuffer {
            parser: crate::terminal::vt_parser(rows, cols, 5000),
            find_query: String::new(),
            find_positions: Vec::new(),
            find_active: -1,
            find_dirty: false,
            search_history_mode: false,
            command_running: false,
            backpressure: false,
            find_cursor: None,
            is_dark: false,
            output_highlight: crate::terminal::OutputHighlightPreset::Off,
            custom_highlight_rules: Vec::new(),
            json_format_output: false,
            vt100_drawing: false,
            charset: crate::terminal::CharsetTracker::default(),
            interactive_echo_until: std::time::Instant::now(),
            sel_anchor: None,
            sel_focus: None,
            sel_ranges: Vec::new(),
            mouse_tracked: false,
            focus_reporting: false,
            modify_other_keys: 0,
            key_caps: crate::terminal::xterm_key_caps(),
            history: VecDeque::new(),
            prev: Vec::new(),
            view_offset: 0,
            scroll_accum: 0.0,
            displayed_text: Vec::new(),
            action_links: Vec::new(),
            action_link_flags: crate::terminal::ActionLinkFlags::default(),
            csi_state: CsiState::Normal,
            csi_pending: Vec::new(),
            osc52_clipboard: None,
            raw: VecDeque::new(),
            session_log: None,
            session_log_spec: None,
            reflow_gen: 0,
        }
    }

    /// A stream of lines longer than 40 but shorter than 80 cols, so the
    /// 80-col to 40-col reflow visibly rewraps them.
    fn wrapping_stream() -> Vec<u8> {
        let mut stream = Vec::new();
        for i in 0..60 {
            stream.extend_from_slice(format!("{:03} ", i).as_bytes());
            stream.extend_from_slice(b"x".repeat(50).as_slice());
            stream.extend_from_slice(b"\r\n");
        }
        stream
    }

    fn plain_lines(b: &TermBuffer) -> Vec<String> {
        b.history.iter().map(|line| line.plain().to_string()).collect()
    }

    fn screen_lines(b: &TermBuffer) -> Vec<String> {
        let screen = b.parser.screen();
        let (rows, cols) = screen.dims();
        (0..rows)
            .map(|row| build_row(screen, row, cols).0)
            .collect()
    }

    #[test]
    fn term_buffer_is_send() {
        // The reflow replay runs on a worker thread, so the snapshot buffer
        // must cross one (the session-log handle is excluded by the
        // snapshot itself).
        fn assert_send<T: Send>() {}
        assert_send::<TermBuffer>();
    }

    #[test]
    fn snapshot_keeps_only_the_replay_stream() {
        let mut live = fresh(24, 80);
        live.ingest_display_bytes(&wrapping_stream());
        assert!(!live.raw.is_empty());
        let mut snap = live.reflow_snapshot();
        assert_eq!(snap.raw, live.raw);
        assert!(snap.history.is_empty());
        assert_eq!(snap.parser.screen().dims(), (24, 80));
        assert!(snap.session_log.is_none());
    }

    #[test]
    fn off_thread_reflow_matches_synchronous() {
        let stream = wrapping_stream();
        let mut live = fresh(24, 80);
        live.ingest_display_bytes(&stream);
        let mut reference = fresh(24, 80);
        reference.ingest_display_bytes(&stream);
        let snap_raw: Vec<u8> = live.raw.iter().copied().collect();

        // The synchronous reference path.
        reference.reflow(40, 60);

        // The off-thread path: snapshot, replay on a worker thread, transplant
        // while the retained stream is still byte-identical.
        let mut snap = live.reflow_snapshot();
        let job = std::thread::spawn(move || {
            snap.reflow(40, 60);
            snap
        });
        let replayed = job.join().unwrap();
        let live_raw: Vec<u8> = live.raw.iter().copied().collect();
        assert_eq!(live_raw, snap_raw, "idle stream must still match the snapshot");
        live.transplant_reflow(replayed);

        assert_eq!(live.parser.screen().dims(), reference.parser.screen().dims());
        assert_eq!(plain_lines(&live), plain_lines(&reference));
        assert_eq!(screen_lines(&live), screen_lines(&reference));
    }

    #[test]
    fn stream_movement_detects_the_fallback_case() {
        // The settled replay only transplants while the retained stream is
        // byte-identical to the snapshot; any new output (append) or
        // front-trim changes it.
        let live = fresh(24, 80);
        let snap_raw: Vec<u8> = Vec::new();
        let mut moved = live;
        moved.ingest_display_bytes(b"new output\r\n");
        let moved_raw: Vec<u8> = moved.raw.iter().copied().collect();
        assert_ne!(moved_raw, snap_raw);
    }

    #[test]
    fn generation_guard_rejects_a_superseded_job() {
        let mut live = fresh(24, 80);
        let job_gen = live.bump_reflow_gen();
        live.bump_reflow_gen(); // a newer resize settled while the job ran
        assert_ne!(live.reflow_gen, job_gen, "stale job must be dropped");
        assert_eq!(live.reflow_gen, job_gen + 1);
    }
}
mod focus_reporting_tests {
    use super::focus_reporting_mode;

    #[test]
    fn enable_and_disable_are_recognised() {
        assert_eq!(focus_reporting_mode(b"\x1b[?1004h"), Some(true));
        assert_eq!(focus_reporting_mode(b"\x1b[?1004l"), Some(false));
    }

    #[test]
    fn combined_mode_lists_mentioning_1004_are_honoured() {
        assert_eq!(focus_reporting_mode(b"\x1b[?1;1004h"), Some(true));
        assert_eq!(focus_reporting_mode(b"\x1b[?1004;1002;1006l"), Some(false));
    }

    #[test]
    fn other_modes_and_junk_are_ignored() {
        assert_eq!(focus_reporting_mode(b"\x1b[?1002h"), None);
        assert_eq!(focus_reporting_mode(b"\x1b[?1049l"), None);
        assert_eq!(focus_reporting_mode(b"\x1b[?1004;h"), None);
        assert_eq!(focus_reporting_mode(b"\x1b[1004h"), None);
        assert_eq!(focus_reporting_mode(b"\x1b[?1004"), None);
    }
}

#[cfg(test)]
mod modify_other_keys_tests {
    use super::{modify_other_keys_mode, terminal_query, TerminalQuery};

    #[test]
    fn set_and_reset_are_recognised() {
        assert_eq!(modify_other_keys_mode(b"\x1b[>4;2m"), Some(2));
        assert_eq!(modify_other_keys_mode(b"\x1b[>4;1m"), Some(1));
        assert_eq!(modify_other_keys_mode(b"\x1b[>4;0m"), Some(0));
        assert_eq!(modify_other_keys_mode(b"\x1b[>4m"), Some(0));
        assert_eq!(modify_other_keys_mode(b"\x1b[>4n"), Some(0));
    }

    #[test]
    fn other_resources_and_junk_are_ignored() {
        assert_eq!(modify_other_keys_mode(b"\x1b[>1;2m"), None);
        assert_eq!(modify_other_keys_mode(b"\x1b[>2m"), None);
        assert_eq!(modify_other_keys_mode(b"\x1b[>4;m"), None);
        assert_eq!(modify_other_keys_mode(b"\x1b[>4;x m"), None);
        assert_eq!(modify_other_keys_mode(b"\x1b[4;2m"), None);
        assert_eq!(modify_other_keys_mode(b"\x1b[>4;2"), None);
    }

    #[test]
    fn the_query_is_recognised() {
        assert_eq!(terminal_query(b"\x1b[?4m"), Some(TerminalQuery::ModifyOtherKeys));
        assert_eq!(terminal_query(b"\x1b[?4h"), None);
    }
}
