//! A small lexer-based statement splitter.
//!
//! Phase 0 scope: SQLite. It respects single-quoted strings, double-quoted,
//! backtick, and bracket identifiers, `--` and `/* */` comments, and
//! `CREATE TRIGGER ... BEGIN ... END` bodies. It never parses SQL, so vendor
//! syntax cannot make it fail; it only decides where `;` ends a statement.

use std::ops::Range;

/// One statement found in a script. Offsets are byte offsets into the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementSpan {
    /// The statement text without surrounding whitespace or the `;`.
    pub range: Range<usize>,
    /// Through the terminating `;` when there is one. Used to decide which
    /// statement a cursor sitting just after a `;` belongs to.
    pub extent: Range<usize>,
}

impl StatementSpan {
    #[must_use]
    pub fn text<'a>(&self, sql: &'a str) -> &'a str {
        &sql[self.range.clone()]
    }
}

/// Splits `sql` into statements, skipping empty or comment-only ones.
#[must_use]
pub fn split_statements(sql: &str) -> Vec<StatementSpan> {
    Splitter::new(sql).run()
}

/// Finds the statement a cursor at byte `offset` refers to.
///
/// A cursor inside a statement (or right after its `;`) selects it. A cursor
/// in blank space between statements selects the closest statement before it,
/// or the first statement after it when there is none before.
#[must_use]
pub fn statement_at(sql: &str, offset: usize) -> Option<StatementSpan> {
    let spans = split_statements(sql);
    if let Some(span) = spans.iter().find(|s| s.extent.contains(&offset)) {
        return Some(span.clone());
    }
    spans
        .iter()
        .rev()
        .find(|s| s.extent.end <= offset)
        .or_else(|| spans.first())
        .cloned()
}

struct Splitter<'a> {
    sql: &'a str,
    bytes: &'a [u8],
    pos: usize,
    spans: Vec<StatementSpan>,
    /// Start of the current statement's first meaningful token.
    stmt_start: Option<usize>,
    /// End of the current statement's last meaningful token.
    stmt_end: usize,
    /// Leading keywords of the current statement, upper-cased, for trigger
    /// detection.
    leading_words: Vec<String>,
    trigger: TriggerState,
    case_depth: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TriggerState {
    None,
    /// Saw `CREATE [TEMP] TRIGGER`; waiting for `BEGIN`.
    Header,
    /// Inside `BEGIN ... END`; semicolons do not end the statement.
    Body,
}

impl<'a> Splitter<'a> {
    fn new(sql: &'a str) -> Self {
        Self {
            sql,
            bytes: sql.as_bytes(),
            pos: 0,
            spans: Vec::new(),
            stmt_start: None,
            stmt_end: 0,
            leading_words: Vec::new(),
            trigger: TriggerState::None,
            case_depth: 0,
        }
    }

    fn run(mut self) -> Vec<StatementSpan> {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'-' if self.peek(1) == Some(b'-') => self.skip_line_comment(),
                b'/' if self.peek(1) == Some(b'*') => self.skip_block_comment(),
                b'\'' | b'"' | b'`' => self.token(|s| s.skip_quoted(b)),
                b'[' => self.token(|s| s.skip_quoted(b']')),
                b';' => {
                    if self.trigger == TriggerState::Body {
                        self.pos += 1;
                        self.stmt_end = self.pos;
                    } else {
                        self.finish(self.pos + 1);
                        self.pos += 1;
                    }
                }
                _ if b.is_ascii_whitespace() => self.pos += 1,
                _ if is_word_byte(b) => self.word(),
                _ => self.token(|s| s.pos += s.char_len()),
            }
        }
        self.finish(self.bytes.len());
        self.spans
    }

    fn peek(&self, ahead: usize) -> Option<u8> {
        self.bytes.get(self.pos + ahead).copied()
    }

    fn char_len(&self) -> usize {
        self.sql[self.pos..]
            .chars()
            .next()
            .map_or(1, char::len_utf8)
    }

    /// Records a meaningful token spanning whatever `advance` consumes.
    fn token(&mut self, advance: impl FnOnce(&mut Self)) {
        let start = self.pos;
        advance(self);
        self.stmt_start.get_or_insert(start);
        self.stmt_end = self.pos;
    }

    fn word(&mut self) {
        let start = self.pos;
        while self.pos < self.bytes.len() && is_word_byte(self.bytes[self.pos]) {
            self.pos += 1;
        }
        self.stmt_start.get_or_insert(start);
        self.stmt_end = self.pos;
        let word = self.sql[start..self.pos].to_ascii_uppercase();
        self.track_keyword(word);
    }

    fn track_keyword(&mut self, word: String) {
        match self.trigger {
            TriggerState::None => {
                if self.leading_words.len() < 3 {
                    self.leading_words.push(word);
                    let words: Vec<&str> = self.leading_words.iter().map(String::as_str).collect();
                    if matches!(
                        words.as_slice(),
                        ["CREATE", "TRIGGER"] | ["CREATE", "TEMP" | "TEMPORARY", "TRIGGER"]
                    ) {
                        self.trigger = TriggerState::Header;
                    }
                }
            }
            TriggerState::Header => {
                if word == "BEGIN" {
                    self.trigger = TriggerState::Body;
                }
            }
            TriggerState::Body => match word.as_str() {
                "CASE" => self.case_depth += 1,
                "END" if self.case_depth > 0 => self.case_depth -= 1,
                "END" => self.trigger = TriggerState::None,
                _ => {}
            },
        }
    }

    fn skip_line_comment(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
            self.pos += 1;
        }
    }

    fn skip_block_comment(&mut self) {
        self.pos += 2;
        while self.pos < self.bytes.len() {
            if self.bytes[self.pos] == b'*' && self.peek(1) == Some(b'/') {
                self.pos += 2;
                return;
            }
            self.pos += 1;
        }
    }

    /// Skips a quoted token. A doubled closing quote is an escape.
    fn skip_quoted(&mut self, close: u8) {
        self.pos += 1;
        while self.pos < self.bytes.len() {
            if self.bytes[self.pos] == close {
                if self.peek(1) == Some(close) {
                    self.pos += 2;
                    continue;
                }
                self.pos += 1;
                return;
            }
            self.pos += 1;
        }
    }

    fn finish(&mut self, extent_end: usize) {
        if let Some(start) = self.stmt_start.take() {
            self.spans.push(StatementSpan {
                range: start..self.stmt_end,
                extent: start..extent_end,
            });
        }
        self.leading_words.clear();
        self.trigger = TriggerState::None;
        self.case_depth = 0;
    }
}

const fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str) -> Vec<&str> {
        split_statements(sql).iter().map(|s| s.text(sql)).collect()
    }

    #[test]
    fn splits_on_semicolons_and_trims() {
        assert_eq!(
            texts("  SELECT 1 ;\nSELECT 2;SELECT 3  "),
            ["SELECT 1", "SELECT 2", "SELECT 3"]
        );
    }

    #[test]
    fn skips_empty_and_comment_only_statements() {
        assert_eq!(texts(";;  -- note\n; /* x */ ;"), Vec::<&str>::new());
        assert_eq!(texts("-- lead\nSELECT 1; -- trail"), ["SELECT 1"]);
    }

    #[test]
    fn ignores_semicolons_in_strings_identifiers_and_comments() {
        let sql = "SELECT 'a;b''c;', \"x;y\", `p;q`, [r;s] /* ; */ -- ;\nFROM t; SELECT 2";
        assert_eq!(
            texts(sql),
            [
                "SELECT 'a;b''c;', \"x;y\", `p;q`, [r;s] /* ; */ -- ;\nFROM t",
                "SELECT 2"
            ]
        );
    }

    #[test]
    fn keeps_trigger_bodies_whole() {
        let sql = "CREATE TEMP TRIGGER tr AFTER INSERT ON t BEGIN \
                   UPDATE t SET x = CASE WHEN 1 THEN 2 END; DELETE FROM u; END; SELECT 1";
        let parts = texts(sql);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts[0].ends_with("END"));
        assert_eq!(parts[1], "SELECT 1");
    }

    #[test]
    fn unterminated_tokens_run_to_the_end() {
        assert_eq!(texts("SELECT 'oops; SELECT 2"), ["SELECT 'oops; SELECT 2"]);
        assert_eq!(texts("SELECT 1 /* open ; "), ["SELECT 1"]);
    }

    #[test]
    fn handles_multibyte_text() {
        assert_eq!(
            texts("SELECT 'é;ü'; SELECT '日本'"),
            ["SELECT 'é;ü'", "SELECT '日本'"]
        );
    }

    #[test]
    fn resolves_the_statement_under_the_cursor() {
        let sql = "SELECT 1;\n\nSELECT 2;\nSELECT 3";
        let at = |offset| statement_at(sql, offset).map(|s| s.text(sql));
        assert_eq!(at(0), Some("SELECT 1"));
        assert_eq!(at(9), Some("SELECT 1"), "just after the semicolon");
        assert_eq!(at(10), Some("SELECT 1"), "blank line after statement 1");
        assert_eq!(at(11), Some("SELECT 2"));
        assert_eq!(at(sql.len()), Some("SELECT 3"));
        let adjacent = "DELETE FROM t;SELECT 2";
        assert_eq!(
            statement_at(adjacent, "DELETE FROM t;".len()).map(|s| s.text(adjacent)),
            Some("SELECT 2")
        );
        assert_eq!(
            statement_at("  \n SELECT 9", 0).map(|s| s.range),
            Some(4..12)
        );
        assert_eq!(statement_at("  ", 1), None);
    }
}
