use anyhow::{Result, anyhow, bail};
use shakmaty::fen::Fen;
use shakmaty::san::{San, SanPlus};
use shakmaty::uci::UciMove;
use shakmaty::{
    CastlingMode, CastlingSide, Chess, Color, EnPassantMode, Position as ShakPosition, Role,
};

const START_FEN: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1";

/// Defaults for FEN fields 2–6 when omitted (active color, castling, en passant, halfmove, fullmove).
const FEN_FIELD_DEFAULTS: [&str; 5] = ["w", "-", "-", "0", "1"];

/// Pad a partial FEN (1–5 fields) with standard defaults for missing trailing fields.
fn pad_fen(fen: &str) -> String {
    let parts: Vec<&str> = fen.split_whitespace().collect();
    if parts.is_empty() || parts.len() >= 6 {
        return fen.trim().to_string();
    }
    let mut fields = parts;
    fields.extend_from_slice(&FEN_FIELD_DEFAULTS[fields.len() - 1..]);
    fields.join(" ")
}

#[derive(Clone, Debug)]
pub struct Position {
    pub fen: String,
    board: [[char; 8]; 8],
}

impl Default for Position {
    fn default() -> Self {
        Self::from_fen(START_FEN).expect("start position is valid")
    }
}

impl Position {
    pub fn from_fen(fen: &str) -> Result<Self> {
        let fen = pad_fen(fen);
        let board_part = fen.split_whitespace().next().unwrap_or(fen.as_str());
        let mut board = [[' '; 8]; 8];

        let mut rank = 0usize;
        for segment in board_part.split('/') {
            if rank >= 8 {
                bail!("FEN has more than 8 ranks");
            }
            let mut file = 0usize;
            for ch in segment.chars() {
                if ch.is_ascii_digit() {
                    let empty = ch.to_digit(10).unwrap() as usize;
                    file += empty;
                } else if ch.is_ascii_alphabetic() {
                    if file >= 8 {
                        bail!("rank {} has more than 8 files", rank + 1);
                    }
                    board[rank][file] = ch;
                    file += 1;
                } else {
                    bail!("invalid character in FEN board: {ch}");
                }
            }
            if file != 8 {
                bail!("rank {} does not have 8 files", rank + 1);
            }
            rank += 1;
        }
        if rank != 8 {
            bail!("FEN must have 8 ranks, found {rank}");
        }

        Ok(Self { fen, board })
    }

    pub fn board(&self) -> &[[char; 8]; 8] {
        &self.board
    }

    /// Fullmove number from the FEN (defaults to 1).
    pub fn fullmove_number(&self) -> u32 {
        self.fen
            .split_whitespace()
            .nth(5)
            .and_then(|n| n.parse().ok())
            .unwrap_or(1)
            .max(1)
    }

    fn chess(&self) -> Result<Chess> {
        let fen: Fen = self.fen.parse().map_err(|e| anyhow!("invalid FEN: {e}"))?;
        fen.into_position(CastlingMode::Standard)
            .map_err(|e| anyhow!("invalid position: {e}"))
    }

    /// Apply a UCI move and return the new position plus figurine algebraic notation.
    pub fn apply_uci_move_with_fan(&self, uci_move: &str) -> Result<(Self, String)> {
        let pos = self.chess()?;
        let turn = pos.turn();
        let uci: UciMove = uci_move
            .parse()
            .map_err(|e| anyhow!("invalid UCI move: {e}"))?;
        let chess_move = uci
            .to_move(&pos)
            .map_err(|e| anyhow!("illegal move {uci_move}: {e}"))?;
        let fan = san_plus_to_fan(&SanPlus::from_move(pos.clone(), &chess_move), turn);
        let new_pos = pos
            .play(&chess_move)
            .map_err(|e| anyhow!("illegal move {uci_move}: {e}"))?;
        let new_fen = Fen::from_position(new_pos, EnPassantMode::Legal);
        Ok((Self::from_fen(&new_fen.to_string())?, fan))
    }

    /// Apply a move in SAN (e.g. `Nf3`, `O-O`, `exd5`) or UCI (`e2e4`) and return
    /// the new position plus figurine algebraic notation for display.
    pub fn apply_player_move(&self, move_str: &str) -> Result<(Self, String)> {
        if looks_like_uci_move(move_str) {
            return self.apply_uci_move_with_fan(move_str);
        }

        let pos = self.chess()?;
        let turn = pos.turn();
        let san: San = move_str
            .parse()
            .map_err(|_| anyhow!("invalid move: {move_str}"))?;
        let chess_move = san
            .to_move(&pos)
            .map_err(|e| anyhow!("illegal move {move_str}: {e}"))?;
        let fan = san_plus_to_fan(&SanPlus::from_move(pos.clone(), &chess_move), turn);
        let new_pos = pos
            .play(&chess_move)
            .map_err(|e| anyhow!("illegal move {move_str}: {e}"))?;
        let new_fen = Fen::from_position(new_pos, EnPassantMode::Legal);
        Ok((Self::from_fen(&new_fen.to_string())?, fan))
    }

    /// Convert a single UCI move to figurine algebraic notation from this position.
    pub fn uci_to_fan(&self, uci_move: &str) -> Result<String> {
        let pos = self.chess()?;
        let turn = pos.turn();
        let uci: UciMove = uci_move
            .parse()
            .map_err(|e| anyhow!("invalid UCI move: {e}"))?;
        let chess_move = uci
            .to_move(&pos)
            .map_err(|e| anyhow!("illegal move {uci_move}: {e}"))?;
        Ok(san_plus_to_fan(&SanPlus::from_move(pos, &chess_move), turn))
    }

    /// Number a UCI PV in figurine algebraic notation, e.g. `1.e4 e5 2.♘f3`.
    pub fn format_pv_fan(&self, pv: &str) -> String {
        let moves: Vec<&str> = pv.split_whitespace().collect();
        if moves.is_empty() {
            return String::new();
        }

        let Ok(mut pos) = self.chess() else {
            return pv.to_string();
        };

        let mut out = String::new();
        let mut fullmove = self.fullmove_number();
        for (i, uci_move) in moves.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            let black = pos.turn() == Color::Black;
            if !black {
                out.push_str(&format!("{fullmove}."));
            } else if i == 0 {
                out.push_str(&format!("{fullmove}..."));
            }

            let turn = pos.turn();
            let rendered = match uci_move
                .parse::<UciMove>()
                .ok()
                .and_then(|uci| uci.to_move(&pos).ok())
            {
                Some(chess_move) => {
                    let fan = san_plus_to_fan(&SanPlus::from_move(pos.clone(), &chess_move), turn);
                    if let Ok(next) = pos.clone().play(&chess_move) {
                        pos = next;
                    }
                    fan
                }
                None => (*uci_move).to_string(),
            };
            out.push_str(&rendered);

            if black {
                fullmove = fullmove.saturating_add(1);
            }
        }
        out
    }
}

/// UCI coordinate move: `e2e4`, `e7e8q`, etc.
pub fn looks_like_uci_move(line: &str) -> bool {
    let bytes = line.to_ascii_lowercase().into_bytes();
    if bytes.len() < 4 || bytes.len() > 5 {
        return false;
    }
    let file = |b: u8| (b'a'..=b'h').contains(&b);
    let rank = |b: u8| (b'1'..=b'8').contains(&b);
    file(bytes[0])
        && rank(bytes[1])
        && file(bytes[2])
        && rank(bytes[3])
        && (bytes.len() == 4 || (bytes.len() == 5 && matches!(bytes[4], b'q' | b'r' | b'b' | b'n')))
}

/// Syntactically valid SAN using English piece letters (e.g. `Nf3`, `O-O`, `exd5`).
pub fn looks_like_san_move(line: &str) -> bool {
    SanPlus::from_ascii(line.as_bytes()).is_ok() || San::from_ascii(line.as_bytes()).is_ok()
}

fn role_figurine(role: Role, color: Color) -> char {
    match (role, color) {
        (Role::King, Color::White) => '♔',
        (Role::Queen, Color::White) => '♕',
        (Role::Rook, Color::White) => '♖',
        (Role::Bishop, Color::White) => '♗',
        (Role::Knight, Color::White) => '♘',
        (Role::Pawn, Color::White) => '♙',
        (Role::King, Color::Black) => '♚',
        (Role::Queen, Color::Black) => '♛',
        (Role::Rook, Color::Black) => '♜',
        (Role::Bishop, Color::Black) => '♝',
        (Role::Knight, Color::Black) => '♞',
        (Role::Pawn, Color::Black) => '♟',
    }
}

fn san_plus_to_fan(san_plus: &SanPlus, color: Color) -> String {
    let mut out = san_to_fan(&san_plus.san, color);
    if let Some(suffix) = san_plus.suffix {
        out.push(suffix.char());
    }
    out
}

fn san_to_fan(san: &San, color: Color) -> String {
    match *san {
        San::Normal {
            role,
            file,
            rank,
            capture,
            to,
            promotion,
        } => {
            let mut out = String::new();
            if role != Role::Pawn {
                out.push(role_figurine(role, color));
            }
            if let Some(file) = file {
                out.push(file.char());
            }
            if let Some(rank) = rank {
                out.push(rank.char());
            }
            if capture {
                out.push('x');
            }
            out.push_str(&to.to_string());
            if let Some(promotion) = promotion {
                out.push('=');
                out.push(role_figurine(promotion, color));
            }
            out
        }
        San::Castle(side) => match side {
            CastlingSide::KingSide => "O-O".into(),
            CastlingSide::QueenSide => "O-O-O".into(),
        },
        San::Put { role, to } => {
            let mut out = String::new();
            if role != Role::Pawn {
                out.push(role_figurine(role, color));
            }
            out.push('@');
            out.push_str(&to.to_string());
            out
        }
        San::Null => "--".into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PieceColor {
    White,
    Black,
}

pub fn piece_glyph(piece: char) -> Option<(&'static str, PieceColor)> {
    match piece {
        'K' => Some(("♔", PieceColor::White)),
        'Q' => Some(("♕", PieceColor::White)),
        'R' => Some(("♖", PieceColor::White)),
        'B' => Some(("♗", PieceColor::White)),
        'N' => Some(("♘", PieceColor::White)),
        'P' => Some(("♙", PieceColor::White)),
        'k' => Some(("♔", PieceColor::Black)),
        'q' => Some(("♕", PieceColor::Black)),
        'r' => Some(("♖", PieceColor::Black)),
        'b' => Some(("♗", PieceColor::Black)),
        'n' => Some(("♘", PieceColor::Black)),
        'p' => Some(("♙", PieceColor::Black)),
        ' ' => None,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOARD: &str = "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR";

    #[test]
    fn pad_fen_board_only() {
        assert_eq!(pad_fen(BOARD), format!("{BOARD} w - - 0 1"));
    }

    #[test]
    fn pad_fen_partial_fields() {
        assert_eq!(
            pad_fen(&format!("{BOARD} b KQ")),
            format!("{BOARD} b KQ - 0 1")
        );
    }

    #[test]
    fn pad_fen_full_unchanged() {
        let full = START_FEN;
        assert_eq!(pad_fen(full), full);
    }

    #[test]
    fn from_fen_pads_before_parse() {
        let pos = Position::from_fen(BOARD).unwrap();
        assert_eq!(pos.fen, format!("{BOARD} w - - 0 1"));
    }

    #[test]
    fn apply_uci_move_e2e4() {
        let start = Position::default();
        let (after, fan) = start.apply_uci_move_with_fan("e2e4").unwrap();
        assert_eq!(fan, "e4");
        assert!(
            after
                .fen
                .starts_with("rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR")
        );
        assert!(after.fen.contains(" b "));
        assert_eq!(after.fullmove_number(), 1);
    }

    #[test]
    fn side_to_move_and_fullmove_from_fen() {
        let start = Position::default();
        assert!(start.fen.contains(" w "));
        assert_eq!(start.fullmove_number(), 1);

        let mid = Position::from_fen(&format!("{BOARD} b KQkq - 0 12")).unwrap();
        assert!(mid.fen.contains(" b "));
        assert_eq!(mid.fullmove_number(), 12);
    }

    #[test]
    fn apply_player_move_accepts_san_and_uci() {
        let start = Position::default();
        let (after_san, fan) = start.apply_player_move("Nf3").unwrap();
        assert_eq!(fan, "♘f3");
        assert!(after_san.fen.contains("5N2"));

        let (after_uci, fan) = start.apply_player_move("e2e4").unwrap();
        assert_eq!(fan, "e4");
        assert!(after_uci.fen.contains("4P3"));
    }

    #[test]
    fn format_pv_fan_uses_figurines() {
        let start = Position::default();
        assert_eq!(start.format_pv_fan("e2e4 e7e5 g1f3"), "1.e4 e5 2.♘f3");
    }

    #[test]
    fn looks_like_san_and_uci() {
        assert!(looks_like_uci_move("e2e4"));
        assert!(looks_like_san_move("Nf3"));
        assert!(looks_like_san_move("O-O"));
        assert!(looks_like_san_move("e4"));
        assert!(!looks_like_san_move("go"));
    }
}
