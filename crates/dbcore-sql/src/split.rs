//! A lexer-based, dialect-aware statement splitter.
//!
//! It never parses SQL, so vendor syntax cannot make it fail; it only decides
//! where a statement ends. It understands each dialect's strings, quoted
//! identifiers, and comments, plus:
//!
//! - PostgreSQL: nested `/* */` comments, `E'...'` escape strings,
//!   `$$`/`$tag$` dollar quoting, and `BEGIN ATOMIC ... END` bodies.
//! - MySQL/MariaDB: `#` and `-- ` comments, backslash escapes, client-side
//!   `DELIMITER` lines, and `BEGIN ... END` bodies of routines, triggers, and
//!   events written without `DELIMITER`.
//! - SQLite: `CREATE TRIGGER ... BEGIN ... END` bodies, and backtick or
//!   bracket identifiers.
//! - SQL Server: `GO` lines separate batches; `;` does not split a batch,
//!   because variables are scoped to it.

use std::ops::Range;

/// The SQL dialect whose lexical rules apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dialect {
    Sqlite,
    Postgres,
    /// MySQL and MariaDB.
    Mysql,
    /// SQL Server (T-SQL).
    Mssql,
}

/// One statement found in a script. Offsets are byte offsets into the input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementSpan {
    /// The statement text without surrounding whitespace or the delimiter.
    pub range: Range<usize>,
    /// Through the terminating delimiter when there is one. Used to decide
    /// which statement a cursor sitting just after a `;` belongs to.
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
pub fn split_statements(sql: &str, dialect: Dialect) -> Vec<StatementSpan> {
    Splitter::new(sql, dialect).run()
}

/// Finds the statement a cursor at byte `offset` refers to.
///
/// A cursor inside a statement (or right after its delimiter) selects it. A
/// cursor in blank space between statements selects the closest statement
/// before it, or the first statement after it when there is none before.
#[must_use]
pub fn statement_at(sql: &str, offset: usize, dialect: Dialect) -> Option<StatementSpan> {
    let spans = split_statements(sql, dialect);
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

/// Tracks compound bodies whose inner `;` must not end the statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    None,
    /// The statement can contain a body (`CREATE TRIGGER`, a MySQL routine);
    /// waiting for `BEGIN`.
    Header,
    /// Inside a body; `Splitter::open` holds the constructs to close.
    Body,
}

/// A construct inside a body that a later `END` closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Opener {
    Begin,
    Case,
}

/// A keyword whose meaning depends on the next word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    None,
    /// `END` seen: `END IF`/`END LOOP`/... close constructs that are not
    /// tracked; anything else closes the innermost `BEGIN` or `CASE`.
    End,
    /// PostgreSQL `BEGIN`: a body only when followed by `ATOMIC`.
    Begin,
}

/// Leading words kept to recognize statements that contain bodies.
const LEADING_WORDS: usize = 8;

struct Splitter<'a> {
    sql: &'a str,
    bytes: &'a [u8],
    dialect: Dialect,
    pos: usize,
    spans: Vec<StatementSpan>,
    /// Start of the current statement's first meaningful token.
    stmt_start: Option<usize>,
    /// End of the current statement's last meaningful token.
    stmt_end: usize,
    leading_words: [&'a str; LEADING_WORDS],
    leading_len: usize,
    block: Block,
    /// Open constructs inside a body, innermost last.
    open: Vec<Opener>,
    pending: Pending,
    /// MySQL's client-side statement delimiter.
    delimiter: String,
    /// Only whitespace since the last newline (or the start).
    line_start: bool,
}

impl<'a> Splitter<'a> {
    fn new(sql: &'a str, dialect: Dialect) -> Self {
        Self {
            sql,
            bytes: sql.as_bytes(),
            dialect,
            pos: 0,
            spans: Vec::new(),
            stmt_start: None,
            stmt_end: 0,
            leading_words: [""; LEADING_WORDS],
            leading_len: 0,
            block: Block::None,
            open: Vec::new(),
            pending: Pending::None,
            delimiter: String::from(";"),
            line_start: true,
        }
    }

    fn run(mut self) -> Vec<StatementSpan> {
        while self.pos < self.bytes.len() {
            if self.line_start && self.directive_line() {
                continue;
            }
            let b = self.bytes[self.pos];
            if b == b'\n' {
                self.line_start = true;
                self.pos += 1;
                continue;
            }
            if let Some(len) = self.whitespace_len() {
                self.pos += len;
                continue;
            }
            self.line_start = false;
            if self.is_at_delimiter() {
                let _ = self.resolve_pending(None);
                if self.block == Block::Body {
                    self.pos += self.delimiter.len();
                    self.stmt_end = self.pos;
                } else {
                    let end = self.pos + self.delimiter.len();
                    self.finish(end);
                    self.pos = end;
                }
                continue;
            }
            match b {
                b'-' if self.peek(1) == Some(b'-') && self.is_dash_comment() => {
                    self.skip_line_comment();
                }
                b'#' if self.dialect == Dialect::Mysql => self.skip_line_comment(),
                b'/' if self.peek(1) == Some(b'*') => {
                    if self.dialect == Dialect::Mysql
                        && (self.sql[self.pos..].starts_with("/*!")
                            || self.sql[self.pos..].starts_with("/*M!"))
                    {
                        self.token(Self::skip_block_comment);
                    } else {
                        self.skip_block_comment();
                    }
                }
                b'\'' => {
                    let _ = self.resolve_pending(None);
                    self.token(|s| s.skip_string(b'\'', s.has_backslash_strings(), true));
                }
                b'"' => {
                    let _ = self.resolve_pending(None);
                    self.token(|s| s.skip_string(b'"', s.dialect == Dialect::Mysql, true));
                }
                b'`' if matches!(self.dialect, Dialect::Mysql | Dialect::Sqlite) => {
                    let _ = self.resolve_pending(None);
                    self.token(|s| s.skip_string(b'`', false, true));
                }
                b'[' if matches!(self.dialect, Dialect::Sqlite | Dialect::Mssql) => {
                    let _ = self.resolve_pending(None);
                    let doubled = self.dialect == Dialect::Mssql;
                    self.token(|s| s.skip_string(b']', false, doubled));
                }
                b'$' if self.dialect == Dialect::Postgres && self.dollar_tag().is_some() => {
                    let _ = self.resolve_pending(None);
                    self.token(Self::skip_dollar_quoted);
                }
                _ if is_word_byte(b) => self.word(),
                _ => {
                    let _ = self.resolve_pending(None);
                    self.token(|s| s.pos += s.char_len());
                }
            }
        }
        let _ = self.resolve_pending(None);
        self.finish(self.bytes.len());
        self.spans
    }

    fn peek(&self, ahead: usize) -> Option<u8> {
        self.bytes.get(self.pos + ahead).copied()
    }

    /// The byte length of the whitespace character at `pos`, if it is one.
    /// Any Unicode whitespace counts, so invisible characters never form a
    /// statement of their own.
    fn whitespace_len(&self) -> Option<usize> {
        let b = self.bytes[self.pos];
        if b < 0x80 {
            return (b as char).is_whitespace().then_some(1);
        }
        let c = self.sql[self.pos..].chars().next()?;
        c.is_whitespace().then(|| c.len_utf8())
    }

    fn char_len(&self) -> usize {
        self.sql[self.pos..]
            .chars()
            .next()
            .map_or(1, char::len_utf8)
    }

    fn is_at_delimiter(&self) -> bool {
        match self.dialect {
            // T-SQL batches end only at `GO`.
            Dialect::Mssql => false,
            Dialect::Mysql => self.sql[self.pos..].starts_with(self.delimiter.as_str()),
            Dialect::Sqlite | Dialect::Postgres => self.bytes[self.pos] == b';',
        }
    }

    /// MySQL treats `--` as a comment only when whitespace follows.
    fn is_dash_comment(&self) -> bool {
        self.dialect != Dialect::Mysql
            || self
                .peek(2)
                .is_none_or(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    }

    /// Whether `'...'` strings treat backslash as an escape.
    const fn has_backslash_strings(&self) -> bool {
        matches!(self.dialect, Dialect::Mysql)
    }

    /// Records a meaningful token spanning whatever `advance` consumes.
    fn token(&mut self, advance: impl FnOnce(&mut Self)) {
        let start = self.pos;
        advance(self);
        self.stmt_start.get_or_insert(start);
        self.stmt_end = self.pos;
    }

    /// Handles a client-side directive occupying a whole line (`DELIMITER`
    /// for MySQL, `GO` for SQL Server). Returns `true` when it consumed one.
    fn directive_line(&mut self) -> bool {
        let line_end = self.sql[self.pos..]
            .find('\n')
            .map_or(self.bytes.len(), |i| self.pos + i);
        let line = self.sql[self.pos..line_end].trim();
        match self.dialect {
            Dialect::Mysql => {
                let mut parts = line.splitn(2, char::is_whitespace);
                let (Some(word), Some(rest)) = (parts.next(), parts.next()) else {
                    return false;
                };
                // Take the first whitespace-delimited token so trailing
                // comments (e.g. `DELIMITER // -- custom`) do not become part
                // of the delimiter.
                let delimiter = rest.split_whitespace().next().unwrap_or_default();
                // Like the mysql client, only at the start of a statement.
                if !word.eq_ignore_ascii_case("delimiter")
                    || delimiter.is_empty()
                    || self.stmt_start.is_some()
                {
                    return false;
                }
                let _ = self.resolve_pending(None);
                self.finish(self.pos);
                self.delimiter = delimiter.to_owned();
            }
            Dialect::Mssql => {
                let line = line.split("--").next().unwrap_or_default().trim_end();
                let mut parts = line.split_whitespace();
                let is_go = parts.next().is_some_and(|w| w.eq_ignore_ascii_case("go"))
                    && parts
                        .next()
                        .is_none_or(|n| n.bytes().all(|b| b.is_ascii_digit()))
                    && parts.next().is_none();
                if !is_go {
                    return false;
                }
                self.finish(self.pos);
            }
            Dialect::Sqlite | Dialect::Postgres => return false,
        }
        self.pos = line_end;
        true
    }

    fn word(&mut self) {
        let start = self.pos;
        let custom_mysql_delim = self.dialect == Dialect::Mysql && self.delimiter != ";";
        while self.pos < self.bytes.len() && is_word_byte(self.bytes[self.pos]) {
            // Stop before a custom MySQL delimiter such as `$$` embedded
            // directly after a keyword (`END$$`, `SELECT 1$$`).
            if custom_mysql_delim && self.pos > start && self.is_at_delimiter() {
                break;
            }
            if self.bytes[self.pos] >= 0x80 {
                if self.whitespace_len().is_some() {
                    break;
                }
                self.pos += self.char_len();
            } else {
                self.pos += 1;
            }
        }
        self.stmt_start.get_or_insert(start);
        self.stmt_end = self.pos;
        let word = &self.sql[start..self.pos];

        // PostgreSQL escape strings: E'it\'s'.
        if self.dialect == Dialect::Postgres
            && word.eq_ignore_ascii_case("E")
            && self.peek(0) == Some(b'\'')
        {
            let _ = self.resolve_pending(None);
            self.token(|s| s.skip_string(b'\'', true, true));
            return;
        }
        if !self.resolve_pending(Some(word)) {
            self.track_keyword(word);
        }
    }

    /// Applies a deferred `END`/`BEGIN` now that the next word (or a
    /// non-word token, `None`) is known. Returns `true` when that word was
    /// part of the construct (`END CASE`, `BEGIN ATOMIC`) and needs no
    /// further handling.
    fn resolve_pending(&mut self, next: Option<&str>) -> bool {
        match std::mem::replace(&mut self.pending, Pending::None) {
            Pending::None => false,
            Pending::Begin => {
                let atomic = next.is_some_and(|w| w.eq_ignore_ascii_case("ATOMIC"));
                if atomic {
                    self.enter_body();
                }
                atomic
            }
            // `END IF`, `END LOOP`, ...: constructs that are not tracked.
            Pending::End
                if next.is_some_and(|w| {
                    w.eq_ignore_ascii_case("IF")
                        || w.eq_ignore_ascii_case("LOOP")
                        || w.eq_ignore_ascii_case("WHILE")
                        || w.eq_ignore_ascii_case("REPEAT")
                }) =>
            {
                true
            }
            Pending::End => {
                // `END`, `END CASE`, or `END label`.
                self.open.pop();
                if self.open.is_empty() {
                    self.block = Block::None;
                }
                next.is_some_and(|w| w.eq_ignore_ascii_case("CASE"))
            }
        }
    }

    fn enter_body(&mut self) {
        self.block = Block::Body;
        self.open.push(Opener::Begin);
    }

    fn track_keyword(&mut self, word: &'a str) {
        if self.leading_len < LEADING_WORDS {
            self.leading_words[self.leading_len] = word;
            self.leading_len += 1;
            if self.block == Block::None && self.has_body_header() {
                self.block = Block::Header;
            }
        }
        // A custom MySQL delimiter already protects bodies, as in the mysql
        // client; tracking them would only risk disagreeing with it.
        if self.dialect == Dialect::Mysql && self.delimiter != ";" {
            return;
        }
        match self.block {
            Block::None => {
                if self.dialect == Dialect::Postgres
                    && word.eq_ignore_ascii_case("BEGIN")
                    && self.leading_len > 0
                    && self.leading_words[0].eq_ignore_ascii_case("CREATE")
                {
                    self.pending = Pending::Begin;
                }
            }
            Block::Header => {
                if word.eq_ignore_ascii_case("BEGIN") {
                    self.enter_body();
                }
            }
            Block::Body => {
                if word.eq_ignore_ascii_case("CASE") {
                    self.open.push(Opener::Case);
                } else if word.eq_ignore_ascii_case("END") {
                    self.pending = Pending::End;
                } else if self.dialect == Dialect::Mysql && word.eq_ignore_ascii_case("BEGIN") {
                    self.open.push(Opener::Begin);
                }
            }
        }
    }

    /// Whether the leading words start a statement that holds a body.
    fn has_body_header(&self) -> bool {
        let words = &self.leading_words[..self.leading_len];
        match self.dialect {
            Dialect::Sqlite => {
                words.len() >= 2
                    && words[0].eq_ignore_ascii_case("CREATE")
                    && (words[1].eq_ignore_ascii_case("TRIGGER")
                        || (words.len() >= 3
                            && (words[1].eq_ignore_ascii_case("TEMP")
                                || words[1].eq_ignore_ascii_case("TEMPORARY"))
                            && words[2].eq_ignore_ascii_case("TRIGGER")))
            }
            Dialect::Mysql => is_mysql_body_header(words),
            Dialect::Postgres | Dialect::Mssql => false,
        }
    }

    fn skip_line_comment(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
            self.pos += 1;
        }
    }

    /// Skips `/* ... */`. PostgreSQL and T-SQL comments nest.
    fn skip_block_comment(&mut self) {
        self.pos += 2;
        let mut depth = 1_u32;
        while self.pos < self.bytes.len() {
            if self.bytes[self.pos] == b'*' && self.peek(1) == Some(b'/') {
                self.pos += 2;
                depth -= 1;
                if depth == 0 {
                    return;
                }
            } else if matches!(self.dialect, Dialect::Postgres | Dialect::Mssql)
                && self.bytes[self.pos] == b'/'
                && self.peek(1) == Some(b'*')
            {
                self.pos += 2;
                depth += 1;
            } else {
                self.pos += 1;
            }
        }
    }

    /// Skips a quoted token. A doubled closing quote is an escape when
    /// `doubled` is set, and a backslash is an escape when `backslash` is set.
    fn skip_string(&mut self, close: u8, backslash: bool, doubled: bool) {
        self.pos += 1;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if backslash && b == b'\\' {
                self.pos += 2;
                continue;
            }
            if b == close {
                if doubled && self.peek(1) == Some(close) {
                    self.pos += 2;
                    continue;
                }
                self.pos += 1;
                return;
            }
            self.pos += 1;
        }
        self.pos = self.pos.min(self.bytes.len());
    }

    /// The `$tag$` opening at `pos`, if any. Tags follow identifier rules and
    /// cannot start with a digit, so `$1` stays a parameter.
    fn dollar_tag(&self) -> Option<&'a str> {
        let rest = &self.sql[self.pos + 1..];
        let end = rest.find('$')?;
        let tag = &rest[..end];
        let valid = tag.bytes().next().is_none_or(|b| !b.is_ascii_digit())
            && tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80);
        valid.then(|| &self.sql[self.pos..self.pos + end + 2])
    }

    fn skip_dollar_quoted(&mut self) {
        let Some(tag) = self.dollar_tag() else {
            self.pos += 1;
            return;
        };
        let body = self.pos + tag.len();
        self.pos = self.sql[body..]
            .find(tag)
            .map_or(self.bytes.len(), |i| body + i + tag.len());
    }

    fn finish(&mut self, extent_end: usize) {
        if let Some(start) = self.stmt_start.take() {
            self.spans.push(StatementSpan {
                range: start..self.stmt_end,
                extent: start..extent_end.max(self.stmt_end),
            });
        }
        self.leading_len = 0;
        self.block = Block::None;
        self.open.clear();
        self.pending = Pending::None;
    }
}

/// Recognizes MySQL `CREATE [OR REPLACE] [DEFINER = ...] [AGGREGATE]
/// (PROCEDURE | FUNCTION | TRIGGER | EVENT)` headers without false-matching
/// statements like `CREATE TABLE event (begin DATETIME)`.
fn is_mysql_body_header(words: &[&str]) -> bool {
    let Some(first) = words.first() else {
        return false;
    };
    if !first.eq_ignore_ascii_case("CREATE") {
        return false;
    }
    let mut i = 1;
    if words.get(i).is_some_and(|w| w.eq_ignore_ascii_case("OR"))
        && words
            .get(i + 1)
            .is_some_and(|w| w.eq_ignore_ascii_case("REPLACE"))
    {
        i += 2;
    }
    if words
        .get(i)
        .is_some_and(|w| w.eq_ignore_ascii_case("DEFINER"))
    {
        i += 1;
        // Quoted definers (`'app'@'%'`) contribute zero words; unquoted
        // definers contribute 1 (`CURRENT_USER`) or 2 (`app` `localhost`).
        let mut skipped = 0;
        while skipped < 2 && i < words.len() {
            if is_mysql_body_keyword(words[i]) || words[i].eq_ignore_ascii_case("AGGREGATE") {
                break;
            }
            i += 1;
            skipped += 1;
        }
    }
    if words
        .get(i)
        .is_some_and(|w| w.eq_ignore_ascii_case("AGGREGATE"))
    {
        i += 1;
    }
    words.get(i).is_some_and(|w| is_mysql_body_keyword(w))
}

fn is_mysql_body_keyword(word: &str) -> bool {
    word.eq_ignore_ascii_case("PROCEDURE")
        || word.eq_ignore_ascii_case("FUNCTION")
        || word.eq_ignore_ascii_case("TRIGGER")
        || word.eq_ignore_ascii_case("EVENT")
}

const fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str, dialect: Dialect) -> Vec<&str> {
        split_statements(sql, dialect)
            .iter()
            .map(|s| s.text(sql))
            .collect()
    }

    fn sqlite(sql: &str) -> Vec<&str> {
        texts(sql, Dialect::Sqlite)
    }

    #[test]
    fn splits_on_semicolons_and_trims() {
        assert_eq!(
            sqlite("  SELECT 1 ;\nSELECT 2;SELECT 3  "),
            ["SELECT 1", "SELECT 2", "SELECT 3"]
        );
    }

    #[test]
    fn skips_empty_and_comment_only_statements() {
        assert_eq!(sqlite(";;  -- note\n; /* x */ ;"), Vec::<&str>::new());
        assert_eq!(sqlite("-- lead\nSELECT 1; -- trail"), ["SELECT 1"]);
    }

    #[test]
    fn ignores_semicolons_in_strings_identifiers_and_comments() {
        let sql = "SELECT 'a;b''c;', \"x;y\", `p;q`, [r;s] /* ; */ -- ;\nFROM t; SELECT 2";
        assert_eq!(
            sqlite(sql),
            [
                "SELECT 'a;b''c;', \"x;y\", `p;q`, [r;s] /* ; */ -- ;\nFROM t",
                "SELECT 2"
            ]
        );
    }

    #[test]
    fn keeps_sqlite_trigger_bodies_whole() {
        let sql = "CREATE TEMP TRIGGER tr AFTER INSERT ON t BEGIN \
                   UPDATE t SET x = CASE WHEN 1 THEN 2 END; DELETE FROM u; END; SELECT 1";
        let parts = sqlite(sql);
        assert_eq!(parts.len(), 2, "{parts:?}");
        assert!(parts[0].ends_with("END"));
        assert_eq!(parts[1], "SELECT 1");
    }

    #[test]
    fn unterminated_tokens_run_to_the_end() {
        assert_eq!(sqlite("SELECT 'oops; SELECT 2"), ["SELECT 'oops; SELECT 2"]);
        assert_eq!(sqlite("SELECT 1 /* open ; "), ["SELECT 1"]);
        assert_eq!(
            texts("SELECT $x$ open; SELECT 2", Dialect::Postgres),
            ["SELECT $x$ open; SELECT 2"]
        );
    }

    #[test]
    fn unicode_whitespace_never_forms_a_statement() {
        assert_eq!(
            sqlite("\u{b}\u{a0}\u{3000};SELECT\u{a0}1\u{2003}"),
            ["SELECT\u{a0}1"]
        );
        assert_eq!(
            sqlite("'\t"),
            ["'\t"],
            "whitespace inside an open string stays"
        );
    }

    #[test]
    fn handles_multibyte_text() {
        assert_eq!(
            sqlite("SELECT 'é;ü'; SELECT '日本'"),
            ["SELECT 'é;ü'", "SELECT '日本'"]
        );
    }

    #[test]
    fn postgres_dollar_quotes_escape_strings_and_nested_comments() {
        let sql = "CREATE FUNCTION f() RETURNS int AS $body$\n\
                   BEGIN RETURN 1; END; -- $$ inside\n$body$ LANGUAGE plpgsql;\n\
                   SELECT $$a;b$$, E'it\\'s;', 'plain\\'; SELECT $1;\n\
                   /* outer /* inner ; */ still comment ; */ SELECT 3";
        assert_eq!(
            texts(sql, Dialect::Postgres),
            [
                "CREATE FUNCTION f() RETURNS int AS $body$\n\
                 BEGIN RETURN 1; END; -- $$ inside\n$body$ LANGUAGE plpgsql",
                "SELECT $$a;b$$, E'it\\'s;', 'plain\\'",
                "SELECT $1",
                // Leading comments are not part of a statement; the nested
                // comment hides both semicolons.
                "SELECT 3",
            ]
        );
        // Identifiers may contain `$` without starting a quote.
        assert_eq!(
            texts("SELECT a$b; SELECT 2", Dialect::Postgres),
            ["SELECT a$b", "SELECT 2"]
        );
    }

    #[test]
    fn postgres_begin_atomic_bodies_stay_whole() {
        let sql = "CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql BEGIN ATOMIC \
                   SELECT CASE WHEN a > 0 THEN 1 ELSE 0 END; SELECT 2; END; SELECT 9; BEGIN; COMMIT";
        assert_eq!(
            texts(sql, Dialect::Postgres),
            [
                "CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql BEGIN ATOMIC \
                 SELECT CASE WHEN a > 0 THEN 1 ELSE 0 END; SELECT 2; END",
                "SELECT 9",
                "BEGIN",
                "COMMIT",
            ]
        );
    }

    #[test]
    fn mysql_comments_escapes_and_delimiters() {
        let sql = "SELECT 'a\\';b', \"q\\\";\" # c;\nFROM t;\n\
                   SELECT 5--1;\n\
                   DELIMITER //\n\
                   CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END//\n\
                   delimiter ;\n\
                   SELECT 3;";
        assert_eq!(
            texts(sql, Dialect::Mysql),
            [
                "SELECT 'a\\';b', \"q\\\";\" # c;\nFROM t",
                "SELECT 5--1",
                "CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END",
                "SELECT 3",
            ]
        );
    }

    #[test]
    fn mysql_routine_bodies_without_delimiter_stay_whole() {
        let sql = "CREATE DEFINER=`app`@`%` PROCEDURE p(IN n INT)\nBEGIN\n\
                   DECLARE i INT DEFAULT 0;\n\
                   lbl: LOOP SET i = i + 1; IF i > n THEN LEAVE lbl; END IF; END LOOP lbl;\n\
                   CASE n WHEN 1 THEN SELECT 1; ELSE BEGIN SELECT 2; END; END CASE;\n\
                   SELECT CASE WHEN n THEN 1 END;\n\
                   END;\nSELECT 'after';\nCREATE FUNCTION f() RETURNS INT RETURN 1;\nSELECT 4";
        let parts = texts(sql, Dialect::Mysql);
        assert_eq!(parts.len(), 4, "{parts:#?}");
        assert!(parts[0].starts_with("CREATE DEFINER") && parts[0].ends_with("END"));
        assert_eq!(parts[1], "SELECT 'after'");
        assert_eq!(parts[2], "CREATE FUNCTION f() RETURNS INT RETURN 1");
        assert_eq!(parts[3], "SELECT 4");
    }

    #[test]
    fn mssql_splits_only_on_go_lines() {
        let sql =
            "DECLARE @x int = 1; SELECT @x;\nGO\n  go 2 -- twice\nSELECT 'GO';\nGOTO_LABEL:\nGO";
        assert_eq!(
            texts(sql, Dialect::Mssql),
            [
                "DECLARE @x int = 1; SELECT @x;",
                "SELECT 'GO';\nGOTO_LABEL:"
            ]
        );
    }

    #[test]
    fn resolves_the_statement_under_the_cursor() {
        let sql = "SELECT 1;\n\nSELECT 2;\nSELECT 3";
        let at = |offset| statement_at(sql, offset, Dialect::Sqlite).map(|s| s.text(sql));
        assert_eq!(at(0), Some("SELECT 1"));
        assert_eq!(at(9), Some("SELECT 1"), "just after the semicolon");
        assert_eq!(at(10), Some("SELECT 1"), "blank line after statement 1");
        assert_eq!(at(11), Some("SELECT 2"));
        assert_eq!(at(sql.len()), Some("SELECT 3"));
        let adjacent = "DELETE FROM t;SELECT 2";
        assert_eq!(
            statement_at(adjacent, "DELETE FROM t;".len(), Dialect::Sqlite)
                .map(|s| s.text(adjacent)),
            Some("SELECT 2")
        );
        assert_eq!(
            statement_at("  \n SELECT 9", 0, Dialect::Sqlite).map(|s| s.range),
            Some(4..12)
        );
        assert_eq!(statement_at("  ", 1, Dialect::Sqlite), None);
    }

    #[test]
    fn mysql_dollar_delimiter_and_trailing_comments() {
        let sql = "DELIMITER $$ -- custom delimiter\n\
                   CREATE PROCEDURE p() BEGIN SELECT 1; END$$\n\
                   DELIMITER ;\n\
                   SELECT 2;";
        assert_eq!(
            texts(sql, Dialect::Mysql),
            ["CREATE PROCEDURE p() BEGIN SELECT 1; END", "SELECT 2",]
        );
    }

    #[test]
    fn mysql_create_table_named_event_does_not_swallow_next_statement() {
        let sql = "CREATE TABLE event (id INT, begin DATETIME); SELECT 2;";
        assert_eq!(
            texts(sql, Dialect::Mysql),
            ["CREATE TABLE event (id INT, begin DATETIME)", "SELECT 2",]
        );
        let with_unquoted_definer =
            "CREATE DEFINER = root@localhost PROCEDURE p() BEGIN SELECT 1; END; SELECT 2;";
        assert_eq!(
            texts(with_unquoted_definer, Dialect::Mysql),
            [
                "CREATE DEFINER = root@localhost PROCEDURE p() BEGIN SELECT 1; END",
                "SELECT 2",
            ]
        );
    }

    #[test]
    fn sqlite_brackets_do_not_treat_double_close_as_escape() {
        assert_eq!(sqlite("SELECT [a]]; SELECT 2"), ["SELECT [a]]", "SELECT 2"]);
        assert_eq!(
            texts("SELECT [a]];\nGO\nSELECT 2", Dialect::Mssql),
            ["SELECT [a]];\nGO\nSELECT 2"]
        );
    }
}
