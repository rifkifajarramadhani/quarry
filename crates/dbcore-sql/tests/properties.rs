//! Property tests: the splitter never panics, always returns well-formed
//! spans, and recovers exactly the statements a script was built from.

use dbcore_sql::{Dialect, classify, split_statements, statement_at};
use proptest::prelude::*;

const DIALECTS: [Dialect; 4] = [
    Dialect::Sqlite,
    Dialect::Postgres,
    Dialect::Mysql,
    Dialect::Mssql,
];

fn dialect() -> impl Strategy<Value = Dialect> {
    prop::sample::select(DIALECTS.to_vec())
}

/// Text biased toward the characters the lexer cares about.
fn sql_like_text() -> impl Strategy<Value = String> {
    let pieces = prop::sample::select(vec![
        ";",
        "'",
        "\"",
        "`",
        "[",
        "]",
        "$",
        "$$",
        "$t$",
        "--",
        "#",
        "/*",
        "*/",
        "\\",
        "\n",
        " ",
        "BEGIN",
        "END",
        "CASE",
        "ATOMIC",
        "CREATE",
        "TRIGGER",
        "PROCEDURE",
        "IF",
        "DELIMITER",
        "GO",
        "E'",
        "é",
        "😀",
        "x",
        "1",
    ]);
    prop::collection::vec(
        prop_oneof![
            pieces.prop_map(str::to_owned),
            any::<char>().prop_map(String::from)
        ],
        0..64,
    )
    .prop_map(|parts| parts.concat())
}

fn config() -> ProptestConfig {
    ProptestConfig {
        // `PROPTEST_CASES=100000` runs a longer soak.
        cases: std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2_000),
        // Regressions are pinned as unit tests instead of files in the tree.
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn spans_are_well_formed_for_any_input(sql in sql_like_text(), dialect in dialect()) {
        let spans = split_statements(&sql, dialect);
        let mut previous_end = 0;
        for span in &spans {
            prop_assert!(span.range.start >= previous_end, "spans overlap: {spans:?}");
            prop_assert!(span.range.start < span.range.end, "empty span: {spans:?}");
            prop_assert!(span.extent.start == span.range.start && span.range.end <= span.extent.end);
            prop_assert!(span.extent.end <= sql.len());
            prop_assert!(sql.is_char_boundary(span.range.start) && sql.is_char_boundary(span.range.end));
            prop_assert!(sql.is_char_boundary(span.extent.end));
            let text = span.text(&sql);
            prop_assert_eq!(text.trim_start(), text, "span text starts with whitespace");
            // Only an unterminated token running to the end keeps trailing
            // whitespace (it belongs to the token).
            prop_assert!(
                text.trim_end() == text || span.range.end == sql.len(),
                "span text ends with whitespace: {:?}", text
            );
            previous_end = span.extent.end;
        }
        for offset in (0..=sql.len()).filter(|o| sql.is_char_boundary(*o)) {
            let found = statement_at(&sql, offset, dialect);
            prop_assert_eq!(found.is_some(), !spans.is_empty());
        }
        // Classification never panics either.
        let _ = classify(&sql, dialect);
    }
}

/// Tokens that may sit inside a statement without ending it or changing
/// body tracking. Several hide a statement delimiter.
fn inner_token(dialect: Dialect) -> impl Strategy<Value = &'static str> {
    let mut tokens = vec![
        "a",
        "t1",
        "42",
        "x_y",
        "SELECT",
        "FROM",
        "=",
        "(",
        ")",
        ",",
        "'a;b'",
        "'it''s;'",
        "''",
        "\"x;y\"",
        "/* ; */",
        "-- ;\n",
        "'é;日本'",
    ];
    match dialect {
        Dialect::Sqlite => tokens.extend(["`p;q`", "[r;s]"]),
        Dialect::Postgres => tokens.extend([
            "$$a;b$$",
            "$t$;'$t$",
            "E'\\';'",
            "/* a /* ; */ b */",
            "$1",
            "a$b",
            "'\\'",
        ]),
        Dialect::Mysql => tokens.extend(["`p;q`", "'a\\';'", "# ;\n", "5--1"]),
        Dialect::Mssql => tokens.extend(["[r;s]", ";", "@v"]),
    }
    prop::sample::select(tokens)
}

fn statement(dialect: Dialect) -> impl Strategy<Value = String> {
    let word = prop::sample::select(vec!["SELECT", "a", "t1", "UPDATE", "x"]);
    (
        word.clone(),
        prop::collection::vec(inner_token(dialect), 0..12),
        word,
    )
        .prop_map(|(first, middle, last)| {
            let mut parts = vec![first];
            parts.extend(middle);
            parts.push(last);
            parts.join(" ")
        })
}

fn script() -> impl Strategy<Value = (Dialect, Vec<String>, String)> {
    dialect().prop_flat_map(|dialect| {
        let separator = prop::sample::select(match dialect {
            Dialect::Mssql => vec!["\nGO\n", "\n  go  \n", "\nGO 2\n"],
            _ => vec![";", ";\n", " ; ", ";\n\n-- gap\n"],
        });
        (
            Just(dialect),
            prop::collection::vec(statement(dialect), 1..6),
            separator,
        )
            .prop_map(|(dialect, statements, separator)| {
                let script = statements.join(separator);
                (dialect, statements, script)
            })
    })
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn recovers_the_exact_statements_of_a_script((dialect, statements, script) in script()) {
        let spans = split_statements(&script, dialect);
        let texts: Vec<&str> = spans.iter().map(|s| s.text(&script)).collect();
        prop_assert_eq!(&texts, &statements, "script: {:?}", script);
        for span in &spans {
            let found = statement_at(&script, span.range.start, dialect);
            prop_assert_eq!(found.as_ref(), Some(span));
        }
    }
}
