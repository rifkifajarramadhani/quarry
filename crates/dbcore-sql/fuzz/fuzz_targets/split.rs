//! Fuzzes the statement splitter in every dialect.
//!
//! Run with `cargo +nightly fuzz run split` from `crates/dbcore-sql`.
//! The splitter must never panic, and every span must lie on character
//! boundaries inside the input, in order and without overlap.

#![no_main]

use dbcore_sql::{Dialect, classify, split_statements, statement_at};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(sql) = std::str::from_utf8(data) else {
        return;
    };
    for dialect in [Dialect::Sqlite, Dialect::Postgres, Dialect::Mysql, Dialect::Mssql] {
        let spans = split_statements(sql, dialect);
        let mut previous_end = 0;
        for span in &spans {
            assert!(span.range.start >= previous_end);
            assert!(span.range.start < span.range.end);
            assert!(span.range.end <= span.extent.end && span.extent.end <= sql.len());
            assert!(sql.is_char_boundary(span.range.start));
            assert!(sql.is_char_boundary(span.range.end));
            previous_end = span.extent.end;
        }
        // `statement_at` only compares offsets, so any offset is valid.
        let _ = statement_at(sql, sql.len() / 2, dialect);
        if sql.len() < 4096 {
            let _ = classify(sql, dialect);
        }
    }
});
