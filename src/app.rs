use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Result, anyhow};

use crate::fen::{Position, looks_like_san_move, looks_like_uci_move};
use crate::uci::UciEngine;

const MAX_ENGINE_LINES: usize = 5_000;

pub struct EngineState {
    pub name: String,
    pub lines: Vec<String>,
    /// Search-wide stats (nodes, nps, time, bestmove, …).
    pub info: BTreeMap<String, String>,
    /// Per-PV properties keyed by MultiPV index (1-based).
    pub pvs: BTreeMap<u32, BTreeMap<String, String>>,
    pv_first_move: Option<String>,
    /// True after `go` until the matching `bestmove` (unless a restart already
    /// issued another `go` while waiting for that `bestmove`).
    searching: bool,
    /// After stopping a live search, ignore `info` until `bestmove` so late lines
    /// from the previous search cannot refill MultiPV slots. Not set when the
    /// engine was idle — otherwise a new `go` would never refill properties.
    suppress_info_properties: bool,
    /// A `go` was sent while still waiting for the prior search's `bestmove`.
    restart_pending: bool,
    engine: Option<UciEngine>,
}

impl EngineState {
    fn new(name: String) -> Self {
        Self {
            name,
            lines: Vec::new(),
            info: BTreeMap::new(),
            pvs: BTreeMap::new(),
            pv_first_move: None,
            searching: false,
            suppress_info_properties: false,
            restart_pending: false,
            engine: None,
        }
    }

    fn clear_properties(&mut self) {
        self.info.clear();
        self.pvs.clear();
        self.pv_first_move = None;
    }

    /// Clear displayed properties. Suppress late info only if a search is live
    /// (so a `bestmove` will arrive); idle engines refill on the next `info`.
    fn begin_new_search(&mut self) {
        self.suppress_info_properties = self.searching;
        self.clear_properties();
    }

    /// Record that a `go` was sent. If we are still draining a prior search,
    /// keep suppressing until its `bestmove`; otherwise accept info immediately.
    fn note_go(&mut self) {
        if self.suppress_info_properties {
            self.restart_pending = true;
        }
        self.searching = true;
    }

    fn push_lines(&mut self, lines: &[String]) {
        if lines.is_empty() {
            return;
        }
        for line in lines {
            if line.starts_with("bestmove ") {
                self.suppress_info_properties = false;
                if self.restart_pending {
                    self.restart_pending = false;
                    self.searching = true;
                } else {
                    self.searching = false;
                }
            } else if line.starts_with("info ")
                && !self.suppress_info_properties
                && !should_skip_info_properties(line)
            {
                parse_info_line(line, &mut self.info, &mut self.pvs, &mut self.pv_first_move);
            }
        }
        self.lines.extend_from_slice(lines);
        if self.lines.len() > MAX_ENGINE_LINES {
            let excess = self.lines.len() - MAX_ENGINE_LINES;
            self.lines.drain(..excess);
        }
    }

    /// Most recent wrapped display rows that fit in `height` terminal rows.
    fn visible_display_lines(&self, height: usize, width: usize) -> Vec<String> {
        if self.lines.is_empty() || height == 0 || width == 0 {
            return Vec::new();
        }

        let mut visible = Vec::with_capacity(height);
        for line in self.lines.iter().rev() {
            for row in wrap_line(line, width).into_iter().rev() {
                visible.push(row);
                if visible.len() == height {
                    visible.reverse();
                    return visible;
                }
            }
        }
        visible.reverse();
        visible
    }
}

pub struct App {
    pub position: Position,
    /// Chronological positions; the last entry is always the current position.
    position_history: Vec<Position>,
    pub engines: Vec<EngineState>,
    pub input: String,
    pub status: String,
    pub should_quit: bool,
    pub engine_tile_visible: bool,
    /// MultiPV count sent to engines; 1 means off. Default is 1.
    pub multipv: u32,
    /// Set by `load <file>`; the main loop loads this config and respawns engines.
    pub pending_load: Option<PathBuf>,
}

impl App {
    pub fn new(engine_names: Vec<String>, multipv: u32) -> Self {
        let (position, status) = match crate::session::load_position() {
            Some(position) => (
                position,
                "Restored position from ~/Tuci.toml; starting engines…".into(),
            ),
            None => (Position::default(), "Starting engines…".into()),
        };
        Self {
            position: position.clone(),
            position_history: vec![position],
            engines: engine_names.into_iter().map(EngineState::new).collect(),
            input: String::new(),
            status,
            should_quit: false,
            engine_tile_visible: false,
            multipv: multipv.max(1),
            pending_load: None,
        }
    }

    /// Quit running engines and replace engine slots; position and history are unchanged.
    pub fn begin_reload(&mut self, engine_names: Vec<String>, multipv: u32) {
        self.quit_all_engines();
        self.engines = engine_names.into_iter().map(EngineState::new).collect();
        self.multipv = multipv.max(1);
        self.status = "Starting engines…".into();
    }

    pub fn attach_engine(&mut self, index: usize, engine: UciEngine) {
        if let Some(slot) = self.engines.get_mut(index) {
            engine.set_option("MultiPV", &self.multipv.to_string());
            engine.set_position_fen(&self.position.fen);
            slot.engine = Some(engine);
        }
        self.update_ready_status();
    }

    pub fn engines_ready(&self) -> bool {
        !self.engines.is_empty() && self.engines.iter().all(|e| e.engine.is_some())
    }

    pub fn any_engine_ready(&self) -> bool {
        self.engines.iter().any(|e| e.engine.is_some())
    }

    pub fn push_engine_lines(&mut self, index: usize, lines: &[String]) {
        if let Some(slot) = self.engines.get_mut(index) {
            slot.push_lines(lines);
        }
    }

    pub fn visible_engine_display_lines(
        &self,
        index: usize,
        height: usize,
        width: usize,
    ) -> Vec<String> {
        self.engines
            .get(index)
            .map(|slot| slot.visible_display_lines(height, width))
            .unwrap_or_default()
    }

    pub fn submit_input(&mut self) -> Result<()> {
        let raw = std::mem::take(&mut self.input);
        let line = expand_input_shorthand(raw.trim());

        if line.to_ascii_lowercase().starts_with("fen ") {
            let fen = line[4..].trim();
            let position = Position::from_fen(fen)?;
            return self.apply_new_position(position, "");
        }

        if line.eq_ignore_ascii_case("move") {
            let uci_move = self
                .engines
                .first()
                .and_then(|e| e.info.get("bestmove"))
                .ok_or_else(|| {
                    anyhow!(
                        "no bestmove available; specify a move (e.g. move Nf3 or e2e4) or wait for engine output"
                    )
                })?;
            let (position, fan) = self.position.apply_uci_move_with_fan(uci_move)?;
            return self.apply_new_position(position, &format!(" (move {fan})"));
        }

        if line.len() > 5 && line[..5].eq_ignore_ascii_case("move ") {
            let move_str = line[5..].trim();
            if move_str.is_empty() {
                return Err(anyhow!(
                    "move requires SAN or UCI (e.g. move Nf3 or move e2e4)"
                ));
            }
            let (position, fan) = self.position.apply_player_move(move_str)?;
            return self.apply_new_position(position, &format!(" (move {fan})"));
        }

        if line.eq_ignore_ascii_case("back") || line.to_ascii_lowercase().starts_with("back ") {
            let steps = if line.eq_ignore_ascii_case("back") {
                1
            } else {
                let arg = line[5..].trim();
                arg.parse::<usize>()
                    .map_err(|_| anyhow!("back requires a positive step count (e.g. back 2)"))?
            };
            if steps == 0 {
                return Err(anyhow!("back requires a positive step count"));
            }
            return self.go_back(steps);
        }

        if line.eq_ignore_ascii_case("start") {
            return self.start_new_game();
        }

        if line.eq_ignore_ascii_case("console show") {
            self.engine_tile_visible = true;
            self.status = "Console shown".into();
            return Ok(());
        }

        if line.eq_ignore_ascii_case("console hide") {
            self.engine_tile_visible = false;
            self.status = "Console hidden".into();
            return Ok(());
        }

        if line.eq_ignore_ascii_case("console") {
            self.engine_tile_visible = !self.engine_tile_visible;
            self.status = if self.engine_tile_visible {
                "Console shown".into()
            } else {
                "Console hidden".into()
            };
            return Ok(());
        }

        if line.eq_ignore_ascii_case("multipv") || line.to_ascii_lowercase().starts_with("multipv ")
        {
            return self.set_multipv_from_input(&line);
        }

        if line.to_ascii_lowercase().starts_with("load ") {
            let filename = line[5..].trim();
            if filename.is_empty() {
                return Err(anyhow!("load requires a config file name"));
            }
            let path = resolve_load_path(filename);
            self.pending_load = Some(path.clone());
            self.status = format!("Loading {}…", path.display());
            return Ok(());
        }

        if !self.engines_ready() {
            return Err(anyhow!("Engines are still starting"));
        }

        if line.eq_ignore_ascii_case("quit") || line.eq_ignore_ascii_case("exit") {
            self.quit_all_engines();
            self.should_quit = true;
            self.status = "Quitting…".into();
            return Ok(());
        }

        if line.eq_ignore_ascii_case("stop") {
            for slot in &self.engines {
                if let Some(engine) = &slot.engine {
                    engine.stop();
                }
            }
            self.status = "Sent: stop".into();
            return Ok(());
        }

        if line.eq_ignore_ascii_case("go") || line.to_ascii_lowercase().starts_with("go ") {
            let args = line.strip_prefix("go").unwrap_or("").trim();
            for slot in &mut self.engines {
                slot.clear_properties();
                slot.note_go();
                if let Some(engine) = &slot.engine {
                    engine.go(args);
                }
            }
            self.status = if args.is_empty() {
                "Sent: go infinite".into()
            } else {
                format!("Sent: go {args}")
            };
            return Ok(());
        }

        Err(anyhow!(
            "Unknown command. Use FEN, SAN/UCI move, config name, fen/move/back/-/start/console/multipv/load/go/stop/quit (empty = best move)"
        ))
    }

    pub fn quit_all_engines(&self) {
        for slot in &self.engines {
            if let Some(engine) = &slot.engine {
                engine.quit();
            }
        }
    }

    fn update_ready_status(&mut self) {
        let ready = self.engines.iter().filter(|e| e.engine.is_some()).count();
        let total = self.engines.len();
        if ready == total {
            self.status =
                "Ready. Enter FEN, SAN/UCI move, config name, or: fen/move/back/-/start/multipv/load/go/stop/quit (empty = best move)"
                    .into();
        } else {
            self.status = format!("Starting engines… ({ready}/{total} ready)");
        }
    }

    fn set_multipv_from_input(&mut self, line: &str) -> Result<()> {
        let lower = line.to_ascii_lowercase();
        let arg = lower.strip_prefix("multipv").unwrap_or("").trim();
        if arg.is_empty() {
            self.status = if self.multipv <= 1 {
                "MultiPV is off (1)".into()
            } else {
                format!("MultiPV is {}", self.multipv)
            };
            return Ok(());
        }
        if arg == "off" {
            return self.apply_multipv(1);
        }
        let n: u32 = arg
            .parse()
            .map_err(|_| anyhow!("multipv requires a positive count (e.g. multipv 3)"))?;
        if n == 0 {
            return Err(anyhow!(
                "multipv requires a positive count (e.g. multipv 3)"
            ));
        }
        self.apply_multipv(n)
    }

    fn apply_multipv(&mut self, n: u32) -> Result<()> {
        self.multipv = n;
        if !self.any_engine_ready() {
            self.status = if n <= 1 {
                "MultiPV off (will apply when engines are ready)".into()
            } else {
                format!("MultiPV {n} (will apply when engines are ready)")
            };
            return Ok(());
        }
        for slot in &mut self.engines {
            if let Some(engine) = &slot.engine {
                engine.stop();
            }
            slot.begin_new_search();
            if let Some(engine) = &slot.engine {
                engine.set_option("MultiPV", &n.to_string());
                engine.set_position_fen(&self.position.fen);
            }
            slot.note_go();
            if let Some(engine) = &slot.engine {
                engine.go("");
            }
        }
        self.status = if n <= 1 {
            "MultiPV off; sent setoption MultiPV 1, go infinite".into()
        } else {
            format!("MultiPV {n}; sent setoption, go infinite")
        };
        Ok(())
    }

    /// Stop search, discard prior engine info, set position, and start analysis.
    fn apply_new_position(&mut self, position: Position, label: &str) -> Result<()> {
        append_position_history(&mut self.position_history, position.clone());
        self.set_position_on_engines(position, label)
    }

    /// Reset to the starting position and clear position history for a new game.
    fn start_new_game(&mut self) -> Result<()> {
        let position = Position::default();
        self.position_history = vec![position.clone()];
        self.set_position_on_engines(position, " (start)")
    }

    fn go_back(&mut self, steps: usize) -> Result<()> {
        if !self.engines_ready() {
            return Err(anyhow!("Engines are still starting"));
        }
        let (position, steps) = rewind_position_history(&mut self.position_history, steps)?;
        self.set_position_on_engines(position, &format!(" (back {steps})"))
    }

    fn set_position_on_engines(&mut self, position: Position, label: &str) -> Result<()> {
        let fen = position.fen.clone();
        for slot in &mut self.engines {
            if let Some(engine) = &slot.engine {
                engine.stop();
            }
            // Clear PVs immediately so MultiPV slots from the opponent's turn
            // cannot linger when the new position has fewer legal moves.
            slot.begin_new_search();
        }
        for slot in &mut self.engines {
            if let Some(engine) = &slot.engine {
                engine.set_position_fen(&fen);
            }
            slot.note_go();
            if let Some(engine) = &slot.engine {
                engine.go("");
            }
        }
        self.position = position;
        let _ = crate::session::save_position(&self.position);
        self.status = format!("Position updated{label}; sent stop, position, go infinite");
        Ok(())
    }
}

fn append_position_history(history: &mut Vec<Position>, position: Position) {
    history.push(position);
}

fn rewind_position_history(history: &mut Vec<Position>, steps: usize) -> Result<(Position, usize)> {
    let len = history.len();
    if len <= 1 {
        return Err(anyhow!("already at the earliest position"));
    }
    let steps = steps.min(len - 1);
    history.truncate(len - steps);
    let position = history
        .last()
        .expect("history non-empty after truncate")
        .clone();
    Ok((position, steps))
}

/// Expand shorthand input: empty → `move`, `-` → `back`, single digit → `multipv <d>`, UCI/SAN → `move …`, FEN-like → `fen …`, existing config → `load …`.
fn expand_input_shorthand(line: &str) -> String {
    if line.is_empty() {
        return "move".into();
    }
    if line == "-" {
        return "back".into();
    }
    if line.len() == 1 && line.as_bytes()[0].is_ascii_digit() {
        return format!("multipv {line}");
    }
    if is_explicit_command(line) {
        return line.into();
    }
    if looks_like_uci_move(line) || looks_like_san_move(line) {
        return format!("move {line}");
    }
    if looks_like_fen(line) {
        return format!("fen {line}");
    }
    if looks_like_loadable_config(line) {
        return format!("load {line}");
    }
    line.into()
}

fn is_explicit_command(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower == "quit"
        || lower == "exit"
        || lower == "stop"
        || lower == "go"
        || lower.starts_with("go ")
        || lower == "move"
        || lower.starts_with("move ")
        || lower == "fen"
        || lower.starts_with("fen ")
        || lower == "back"
        || lower.starts_with("back ")
        || lower == "start"
        || lower == "console"
        || lower == "console show"
        || lower == "console hide"
        || lower == "multipv"
        || lower.starts_with("multipv ")
        || lower == "load"
        || lower.starts_with("load ")
}

/// True when `resolve_load_path(line)` points at an existing config file.
fn looks_like_loadable_config(line: &str) -> bool {
    resolve_load_path(line).is_file()
}

/// If `filename` has no extension, append `.toml`.
pub fn resolve_load_path(filename: &str) -> PathBuf {
    let path = PathBuf::from(filename);
    match path.extension() {
        None => path.with_extension("toml"),
        Some(ext) if ext.is_empty() => path.with_extension("toml"),
        Some(_) => path,
    }
}

/// At least one FEN field (board placement contains `/`).
fn looks_like_fen(line: &str) -> bool {
    line.split_whitespace()
        .next()
        .is_some_and(|part| part.contains('/'))
}

fn should_skip_info_properties(line: &str) -> bool {
    line.starts_with("info string")
}

fn has_score_bound(tokens: &[&str]) -> bool {
    tokens
        .iter()
        .any(|t| *t == "lowerbound" || *t == "upperbound")
}

/// Split `line` into rows of at most `width` columns (character-based).
pub(crate) fn wrap_line(line: &str, width: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }

    let mut rows = Vec::new();
    let mut current = String::new();
    let mut cols = 0usize;
    for ch in line.chars() {
        if cols == width {
            rows.push(std::mem::take(&mut current));
            cols = 0;
        }
        current.push(ch);
        cols += 1;
    }
    rows.push(current);
    rows
}

/// Keys that belong to a specific MultiPV line rather than the overall search.
fn is_pv_local_key(key: &str) -> bool {
    matches!(
        key,
        "score" | "pv" | "depth" | "seldepth" | "wdl" | "multipv"
    )
}

/// Update `info` / `pvs` with key/value pairs from a UCI `info` line.
fn parse_info_line(
    line: &str,
    info: &mut BTreeMap<String, String>,
    pvs: &mut BTreeMap<u32, BTreeMap<String, String>>,
    pv_first_move: &mut Option<String>,
) {
    let Some(rest) = line.strip_prefix("info ") else {
        return;
    };
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    let skip_pv_update = has_score_bound(&tokens);
    let mut line_time: Option<String> = None;
    let mut line_pv: Option<String> = None;
    let mut multipv_index: u32 = 1;
    let mut local: BTreeMap<String, String> = BTreeMap::new();
    let mut i = 0;
    while i < tokens.len() {
        let key = tokens[i];
        if key == "pv" {
            line_pv = Some(tokens[i + 1..].join(" "));
            break;
        }
        if key == "score" {
            if let Some(value) = parse_score_tokens(&tokens, &mut i) {
                local.insert("score".into(), value);
            }
            continue;
        }
        if key == "wdl" {
            if let Some(value) = parse_wdl_tokens(&tokens, &mut i) {
                local.insert("wdl".into(), value);
            }
            continue;
        }
        i += 1;
        if i < tokens.len() {
            let value = tokens[i].to_string();
            if key == "time" {
                line_time = Some(value.clone());
            }
            if key == "multipv"
                && let Ok(n) = value.parse::<u32>()
            {
                multipv_index = n.max(1);
            }
            if is_pv_local_key(key) {
                local.insert(key.into(), value);
            } else {
                info.insert(key.into(), value);
            }
            i += 1;
        }
    }

    let commit_to_pv = line_pv.is_some() || local.contains_key("score");
    if commit_to_pv {
        if multipv_index == 1
            && let Some(pv) = &line_pv
            && let Some(first_move) = pv.split_whitespace().next()
        {
            info.insert("bestmove".into(), first_move.into());
            if pv_first_move.as_deref() != Some(first_move) {
                *pv_first_move = Some(first_move.into());
                if let Some(time) = &line_time {
                    info.insert("bestmovetime".into(), time.clone());
                }
                // Stale higher MultiPV slots can duplicate the new PV1 head.
                pvs.retain(|&k, _| k <= 1);
            }
        }

        let entry = pvs.entry(multipv_index).or_default();
        for (key, value) in local {
            if key != "multipv" {
                entry.insert(key, value);
            }
        }
        if let Some(pv) = line_pv {
            if let Some(first_move) = pv.split_whitespace().next() {
                entry.insert("bestmove".into(), first_move.into());
            }
            if !skip_pv_update {
                entry.insert("pv".into(), pv);
            }
        }
    } else {
        for (key, value) in local {
            if key != "multipv" {
                info.insert(key, value);
            }
        }
    }
}

/// After `wdl`, parse three values joined by spaces.
fn parse_wdl_tokens(tokens: &[&str], i: &mut usize) -> Option<String> {
    *i += 1;
    if *i + 2 >= tokens.len() {
        return None;
    }
    let value = tokens[*i..*i + 3].join(" ");
    *i += 3;
    Some(value)
}

/// After `score`, parse `cp N`, `mate N`, or `cp N upperbound|lowerbound`.
fn parse_score_tokens(tokens: &[&str], i: &mut usize) -> Option<String> {
    *i += 1;
    if *i >= tokens.len() {
        return None;
    }
    let kind = tokens[*i];
    if kind != "cp" && kind != "mate" {
        return None;
    }
    *i += 1;
    let number = tokens.get(*i)?;
    *i += 1;
    let mut value = format!("{kind} {number}");
    if let Some(bound) = tokens.get(*i)
        && (*bound == "upperbound" || *bound == "lowerbound")
    {
        value.push(' ');
        value.push_str(bound);
        *i += 1;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn test_app() -> App {
        App::new(vec!["Engine".into()], 1)
    }

    #[test]
    fn expand_input_shorthand_examples() {
        assert_eq!(expand_input_shorthand(""), "move");
        assert_eq!(expand_input_shorthand("e2e4"), "move e2e4");
        assert_eq!(expand_input_shorthand("e7e8q"), "move e7e8q");
        assert_eq!(expand_input_shorthand("Nf3"), "move Nf3");
        assert_eq!(expand_input_shorthand("O-O"), "move O-O");
        assert_eq!(expand_input_shorthand("e4"), "move e4");
        assert_eq!(
            expand_input_shorthand("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR"),
            "fen rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR"
        );
        assert_eq!(expand_input_shorthand("-"), "back");
        assert_eq!(expand_input_shorthand("3"), "multipv 3");
        assert_eq!(expand_input_shorthand("1"), "multipv 1");
        assert_eq!(expand_input_shorthand("0"), "multipv 0");
        assert_eq!(expand_input_shorthand("12"), "12");
        assert_eq!(expand_input_shorthand("start"), "start");
        assert_eq!(expand_input_shorthand("go depth 10"), "go depth 10");
        assert_eq!(expand_input_shorthand("move d2d4"), "move d2d4");
        assert_eq!(expand_input_shorthand("back 2"), "back 2");
        assert_eq!(
            expand_input_shorthand("fen rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w"),
            "fen rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w"
        );
        if resolve_load_path("stockfish").is_file() {
            assert_eq!(expand_input_shorthand("stockfish"), "load stockfish");
            assert_eq!(
                expand_input_shorthand("stockfish.toml"),
                "load stockfish.toml"
            );
        }
        assert_eq!(
            expand_input_shorthand("definitely_not_a_tuci_config_42"),
            "definitely_not_a_tuci_config_42"
        );
    }

    #[test]
    fn looks_like_loadable_config_checks_resolved_path() {
        assert_eq!(
            looks_like_loadable_config("stockfish"),
            Path::new("stockfish.toml").is_file()
        );
        assert!(!looks_like_loadable_config(
            "definitely_not_a_tuci_config_42"
        ));
    }

    #[test]
    fn looks_like_uci_move_and_fen() {
        assert!(looks_like_uci_move("e2e4"));
        assert!(looks_like_uci_move("E7E8Q"));
        assert!(!looks_like_uci_move("go"));
        assert!(!looks_like_uci_move("e2e"));
        assert!(looks_like_fen("8/8/8/8/4k3/8/4K3/8"));
        assert!(!looks_like_fen("e2e4"));
    }

    #[test]
    fn clear_engine_properties_resets_info_and_pv() {
        let mut app = test_app();
        app.engines[0].info.insert("depth".into(), "10".into());
        app.engines[0]
            .pvs
            .entry(1)
            .or_default()
            .insert("score".into(), "cp 25".into());
        app.engines[0].pv_first_move = Some("e2e4".into());
        app.engines[0].clear_properties();
        assert!(app.engines[0].info.is_empty());
        assert!(app.engines[0].pvs.is_empty());
        assert!(app.engines[0].pv_first_move.is_none());
    }

    #[test]
    fn begin_new_search_clears_pvs_and_ignores_stale_info_until_bestmove() {
        let mut app = test_app();
        app.engines[0].note_go();
        app.push_engine_lines(
            0,
            &[
                "info depth 10 multipv 1 score cp 20 pv e2e4".into(),
                "info depth 10 multipv 2 score cp 10 pv d2d4".into(),
                "info depth 10 multipv 3 score cp 5 pv c2c4".into(),
            ],
        );
        assert_eq!(app.engines[0].pvs.len(), 3);

        // A move stops the prior search and must drop all MultiPV slots so that
        // when the new position has fewer legal moves, opponent lines cannot linger.
        app.engines[0].begin_new_search();
        app.engines[0].note_go();
        assert!(app.engines[0].pvs.is_empty());
        assert!(app.engines[0].suppress_info_properties);

        app.push_engine_lines(
            0,
            &["info depth 11 multipv 3 score cp 5 pv g7g5 g2g4".into()],
        );
        assert!(
            app.engines[0].pvs.is_empty(),
            "stale info after stop must not refill PVs"
        );

        app.push_engine_lines(0, &["bestmove e2e4".into()]);
        app.push_engine_lines(
            0,
            &[
                "info depth 1 multipv 1 score cp 10 pv e7e5".into(),
                "info depth 1 multipv 2 score cp 5 pv c7c5".into(),
            ],
        );
        assert_eq!(app.engines[0].pvs.len(), 2);
        assert!(!app.engines[0].pvs.contains_key(&3));
        assert_eq!(
            app.engines[0].pvs.get(&1).and_then(|p| p.get("pv")),
            Some(&"e7e5".into())
        );
    }

    #[test]
    fn begin_new_search_while_idle_refills_without_waiting_for_bestmove() {
        let mut app = test_app();
        // Engine was not searching (e.g. after stop, or before first go).
        app.engines[0].begin_new_search();
        app.engines[0].note_go();
        assert!(!app.engines[0].suppress_info_properties);

        app.push_engine_lines(0, &["info depth 1 multipv 1 score cp 10 pv e7e5".into()]);
        assert_eq!(
            app.engines[0].pvs.get(&1).and_then(|p| p.get("pv")),
            Some(&"e7e5".into()),
            "idle restart must accept info immediately"
        );
    }

    #[test]
    fn wrap_line_splits_long_text() {
        let rows = wrap_line("abcdefghij", 4);
        assert_eq!(rows, vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn parse_info_line_extracts_properties() {
        let mut info = BTreeMap::new();
        let mut pvs = BTreeMap::new();
        let mut pv_first_move = None;
        parse_info_line(
            "info depth 12 seldepth 20 multipv 1 score cp 25 nodes 1000 nps 500000 time 500 pv e2e4 e7e5",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        assert_eq!(info.get("bestmovetime"), Some(&"500".into()));
        assert_eq!(info.get("nodes"), Some(&"1000".into()));
        assert_eq!(info.get("nps"), Some(&"500000".into()));
        assert_eq!(info.get("bestmove"), Some(&"e2e4".into()));
        let pv1 = pvs.get(&1).expect("pv 1");
        assert_eq!(pv1.get("depth"), Some(&"12".into()));
        assert_eq!(pv1.get("seldepth"), Some(&"20".into()));
        assert_eq!(pv1.get("score"), Some(&"cp 25".into()));
        assert_eq!(pv1.get("pv"), Some(&"e2e4 e7e5".into()));
        assert_eq!(pv1.get("bestmove"), Some(&"e2e4".into()));
    }

    #[test]
    fn parse_info_line_keeps_separate_multipv_entries() {
        let mut info = BTreeMap::new();
        let mut pvs = BTreeMap::new();
        let mut pv_first_move = None;
        parse_info_line(
            "info depth 12 multipv 1 score cp 25 nodes 1000 time 500 pv e2e4 e7e5",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        parse_info_line(
            "info depth 12 multipv 2 score cp 10 nodes 1000 time 500 pv d2d4 d7d5",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        assert_eq!(info.get("bestmove"), Some(&"e2e4".into()));
        assert_eq!(info.get("nodes"), Some(&"1000".into()));
        assert_eq!(pvs.get(&1).unwrap().get("score"), Some(&"cp 25".into()));
        assert_eq!(pvs.get(&1).unwrap().get("pv"), Some(&"e2e4 e7e5".into()));
        assert_eq!(pvs.get(&2).unwrap().get("score"), Some(&"cp 10".into()));
        assert_eq!(pvs.get(&2).unwrap().get("pv"), Some(&"d2d4 d7d5".into()));
        assert_eq!(pvs.get(&2).unwrap().get("bestmove"), Some(&"d2d4".into()));
    }

    #[test]
    fn push_engine_lines_skips_info_properties_for_info_string_only() {
        let mut app = test_app();
        app.push_engine_lines(
            0,
            &[
                "info string debug msg".into(),
                "info depth 10 score cp 50 upperbound pv e2e4 e7e5".into(),
                "info depth 5 nodes 100".into(),
            ],
        );
        assert_eq!(app.engines[0].lines.len(), 3);
        assert_eq!(app.engines[0].info.get("depth"), Some(&"5".into()));
        assert_eq!(app.engines[0].info.get("nodes"), Some(&"100".into()));
        assert_eq!(
            app.engines[0].pvs.get(&1).and_then(|p| p.get("score")),
            Some(&"cp 50 upperbound".into())
        );
        assert_eq!(app.engines[0].info.get("bestmove"), Some(&"e2e4".into()));
        assert_eq!(app.engines[0].pvs.get(&1).and_then(|p| p.get("pv")), None);
    }

    #[test]
    fn parse_info_line_upperbound_updates_score_and_bestmove_not_pv() {
        let mut info = BTreeMap::new();
        let mut pvs = BTreeMap::new();
        let mut pv_first_move = None;
        parse_info_line(
            "info depth 10 score cp 50 upperbound time 100 pv e2e4 e7e5",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        assert_eq!(
            pvs.get(&1).and_then(|p| p.get("score")),
            Some(&"cp 50 upperbound".into())
        );
        assert_eq!(info.get("bestmove"), Some(&"e2e4".into()));
        assert_eq!(info.get("bestmovetime"), Some(&"100".into()));
        assert_eq!(pvs.get(&1).and_then(|p| p.get("pv")), None);

        pvs.clear();
        parse_info_line(
            "info depth 11 score cp 30 pv d2d4 d7d5",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        assert_eq!(
            pvs.get(&1).and_then(|p| p.get("pv")),
            Some(&"d2d4 d7d5".into())
        );
        assert_eq!(info.get("bestmove"), Some(&"d2d4".into()));
    }

    #[test]
    fn parse_info_line_score_mate() {
        let mut info = BTreeMap::new();
        let mut pvs = BTreeMap::new();
        let mut pv_first_move = None;
        parse_info_line(
            "info depth 20 score mate 3 pv e2e4",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        assert_eq!(
            pvs.get(&1).and_then(|p| p.get("score")),
            Some(&"mate 3".into())
        );
    }

    #[test]
    fn parse_info_line_wdl_joins_three_values() {
        let mut info = BTreeMap::new();
        let mut pvs = BTreeMap::new();
        let mut pv_first_move = None;
        parse_info_line(
            "info depth 12 score cp 25 wdl 100 200 700 nodes 1000 pv e2e4",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        let pv1 = pvs.get(&1).unwrap();
        assert_eq!(pv1.get("wdl"), Some(&"100 200 700".into()));
        assert_eq!(pv1.get("score"), Some(&"cp 25".into()));
        assert_eq!(info.get("nodes"), Some(&"1000".into()));
    }

    #[test]
    fn parse_info_line_pv_is_rest_of_line() {
        let mut info = BTreeMap::new();
        let mut pvs = BTreeMap::new();
        let mut pv_first_move = None;
        parse_info_line(
            "info depth 1 pv e2e4 e7e5 g1f3",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        let pv1 = pvs.get(&1).unwrap();
        assert_eq!(pv1.get("depth"), Some(&"1".into()));
        assert_eq!(pv1.get("pv"), Some(&"e2e4 e7e5 g1f3".into()));
    }

    #[test]
    fn bestmovetime_updates_when_pv_head_changes() {
        let mut info = BTreeMap::new();
        let mut pvs = BTreeMap::new();
        let mut pv_first_move = None;

        parse_info_line(
            "info depth 10 time 100 pv e2e4",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        assert_eq!(info.get("bestmovetime"), Some(&"100".into()));

        parse_info_line(
            "info depth 11 time 200 pv e2e4 e7e5",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        assert_eq!(info.get("bestmovetime"), Some(&"100".into()));

        parse_info_line(
            "info depth 12 time 300 pv d2d4",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        assert_eq!(info.get("bestmovetime"), Some(&"300".into()));
    }

    #[test]
    fn higher_multipv_slots_cleared_when_pv1_head_changes() {
        let mut info = BTreeMap::new();
        let mut pvs = BTreeMap::new();
        let mut pv_first_move = None;

        parse_info_line(
            "info depth 10 multipv 1 score cp 30 time 100 pv e2e4 e7e5",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        parse_info_line(
            "info depth 10 multipv 2 score cp 20 time 100 pv d2d4 d7d5",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        parse_info_line(
            "info depth 10 multipv 3 score cp 10 time 100 pv c2c4 c7c5",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );
        assert_eq!(pvs.len(), 3);

        parse_info_line(
            "info depth 11 multipv 1 score cp 25 time 200 pv d2d4 d7d5",
            &mut info,
            &mut pvs,
            &mut pv_first_move,
        );

        assert_eq!(pvs.len(), 1);
        assert!(!pvs.contains_key(&2));
        assert!(!pvs.contains_key(&3));
        assert_eq!(
            pvs.get(&1).and_then(|p| p.get("pv")),
            Some(&"d2d4 d7d5".into())
        );
        assert_eq!(info.get("bestmove"), Some(&"d2d4".into()));
        assert_eq!(info.get("bestmovetime"), Some(&"200".into()));
    }

    #[test]
    fn position_history_and_back() {
        let mut history = vec![Position::default()];
        assert_eq!(history.len(), 1);

        let after_e4 = history[0].apply_player_move("e2e4").unwrap().0;
        append_position_history(&mut history, after_e4);
        assert_eq!(history.len(), 2);

        let after_e5 = history.last().unwrap().apply_player_move("e7e5").unwrap().0;
        append_position_history(&mut history, after_e5);
        assert_eq!(history.len(), 3);
        assert!(history.last().unwrap().fen.contains("4P3/8"));

        let (pos, _) = rewind_position_history(&mut history, 1).unwrap();
        assert_eq!(history.len(), 2);
        assert!(pos.fen.contains("4P3/8"));
        assert!(!pos.fen.contains("4P3/4p3"));

        let (pos, _) = rewind_position_history(&mut history, 1).unwrap();
        assert_eq!(history.len(), 1);
        assert!(
            pos.fen
                .starts_with("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR")
        );

        let after_d4 = pos.apply_player_move("d2d4").unwrap().0;
        append_position_history(&mut history, after_d4.clone());
        assert_eq!(history.len(), 2);
        assert_eq!(history.last().unwrap().fen, after_d4.fen);
    }

    #[test]
    fn rewind_position_history_caps_steps() {
        let mut history = vec![Position::default()];
        let after_e4 = history[0].apply_player_move("e2e4").unwrap().0;
        append_position_history(&mut history, after_e4);
        let (_, steps) = rewind_position_history(&mut history, 99).unwrap();
        assert_eq!(steps, 1);
        assert_eq!(history.len(), 1);
    }

    #[test]
    fn resolve_load_path_adds_toml_extension() {
        assert_eq!(resolve_load_path("stockfish"), Path::new("stockfish.toml"));
        assert_eq!(
            resolve_load_path("configs/analysis"),
            Path::new("configs/analysis.toml")
        );
        assert_eq!(
            resolve_load_path("stockfish.toml"),
            Path::new("stockfish.toml")
        );
        assert_eq!(resolve_load_path("engine.cfg"), Path::new("engine.cfg"));
    }

    #[test]
    fn multipv_command_updates_setting_without_engines() {
        let mut app = test_app();
        assert_eq!(app.multipv, 1);
        app.input = "multipv".into();
        app.submit_input().unwrap();
        assert!(app.status.contains("off"));

        app.input = "multipv 3".into();
        app.submit_input().unwrap();
        assert_eq!(app.multipv, 3);
        assert!(app.status.contains("3"));

        app.input = "multipv off".into();
        app.submit_input().unwrap();
        assert_eq!(app.multipv, 1);

        app.input = "4".into();
        app.submit_input().unwrap();
        assert_eq!(app.multipv, 4);

        app.input = "0".into();
        assert!(app.submit_input().is_err());
    }

    #[test]
    fn start_command_resets_to_starting_position() {
        let mut app = test_app();
        let start = Position::default();
        app.position = start.clone();
        app.position_history = vec![start];
        let after_e4 = app.position.apply_player_move("e2e4").unwrap().0;
        append_position_history(&mut app.position_history, after_e4.clone());
        app.position = after_e4;
        assert_eq!(app.position_history.len(), 2);

        app.input = "start".into();
        app.submit_input().unwrap();

        assert!(
            app.position
                .fen
                .starts_with("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR")
        );
        assert_eq!(app.position_history.len(), 1);
        assert_eq!(app.position_history[0].fen, app.position.fen);
        assert!(app.status.contains("(start)"));
    }

    #[test]
    fn visible_engine_display_lines_shows_wrapped_tail() {
        let mut app = test_app();
        app.push_engine_lines(0, &["short".into(), "0123456789".into()]);
        let visible = app.visible_engine_display_lines(0, 3, 4);
        assert_eq!(visible, vec!["0123", "4567", "89"]);
    }
}
