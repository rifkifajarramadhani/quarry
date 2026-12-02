//! SQL editor context from the dialect tokenizer. Incomplete statements need
//! completion before they can be parsed as full SQL.

use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, Tokenizer, Word};

use crate::classify::{parse_statement, parser_dialect};
use crate::{Dialect, split_statements};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationRef {
    pub namespace: Option<String>,
    pub name: String,
    pub alias: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionTarget {
    Relation { namespace: Option<String> },
    Column { qualifier: Option<String> },
}

#[derive(Debug)]
pub struct CursorContext {
    pub target: CompletionTarget,
    pub prefix: String,
    pub word: String,
    pub relations: Vec<RelationRef>,
}

#[must_use]
pub fn cursor_context(sql: &str, cursor: usize, dialect: Dialect) -> Option<CursorContext> {
    let before = sql.get(..cursor)?;
    let start = before.trim_end_matches(identifier_char).len();
    let end = cursor
        + sql[cursor..]
            .find(|c| !identifier_char(c))
            .unwrap_or(sql.len() - cursor);
    let prefix = &sql[start..cursor];
    let tokens_before = tokens(&sql[..start], dialect)?;
    let tokens_full = tokens(sql, dialect).unwrap_or_else(|| tokens_before.clone());
    let target = match tokens_before.as_slice() {
        [.., marker] if relation_marker(marker) => CompletionTarget::Relation { namespace: None },
        [.., marker, Token::Word(namespace), Token::Period] if relation_marker(marker) => {
            CompletionTarget::Relation {
                namespace: Some(identifier(namespace, dialect)),
            }
        }
        [.., Token::Word(qualifier), Token::Period] => CompletionTarget::Column {
            qualifier: Some(identifier(qualifier, dialect)),
        },
        _ => CompletionTarget::Column { qualifier: None },
    };
    let relations = tokens_full
        .iter()
        .enumerate()
        .filter_map(|(index, token)| {
            if relation_marker(token) {
                relation_at(&tokens_full[index + 1..], dialect)
            } else {
                None
            }
        })
        .take(12)
        .collect();
    Some(CursorContext {
        target,
        prefix: prefix.into(),
        word: sql[start..end].into(),
        relations,
    })
}

fn identifier_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn tokens(sql: &str, dialect: Dialect) -> Option<Vec<Token>> {
    let tokens = Tokenizer::new(parser_dialect(dialect), sql)
        .tokenize()
        .ok()?;
    Some(
        tokens
            .into_iter()
            .filter(|token| !matches!(token, Token::Whitespace(_)))
            .collect(),
    )
}

fn keyword(token: &Token) -> Keyword {
    match token {
        Token::Word(word) if word.quote_style.is_none() => word.keyword,
        _ => Keyword::NoKeyword,
    }
}

fn relation_marker(token: &Token) -> bool {
    matches!(
        keyword(token),
        Keyword::FROM | Keyword::JOIN | Keyword::UPDATE | Keyword::INTO
    )
}

fn identifier(word: &Word, dialect: Dialect) -> String {
    if word.quote_style.is_none() && dialect == Dialect::Postgres {
        word.value.to_ascii_lowercase()
    } else {
        word.value.clone()
    }
}

fn relation_at(tokens: &[Token], dialect: Dialect) -> Option<RelationRef> {
    let (Token::Word(first), rest) = tokens.split_first()? else {
        return None;
    };
    let (namespace, name, tail) = match rest {
        [Token::Period, Token::Word(second), tail @ ..] => (
            Some(identifier(first, dialect)),
            identifier(second, dialect),
            tail,
        ),
        _ => (None, identifier(first, dialect), rest),
    };
    let alias = match tail {
        [as_token, Token::Word(word), ..] if keyword(as_token) == Keyword::AS => {
            Some(identifier(word, dialect))
        }
        [Token::Word(word), ..]
            if word.keyword == Keyword::NoKeyword || word.quote_style.is_some() =>
        {
            Some(identifier(word, dialect))
        }
        _ => None,
    };
    Some(RelationRef {
        namespace,
        name,
        alias,
    })
}

/// Best-effort syntax diagnostics for common statements, leaving unrecognized
/// vendor commands to the database.
#[must_use]
pub fn syntax_errors(sql: &str, dialect: Dialect) -> Vec<usize> {
    split_statements(sql, dialect)
        .into_iter()
        .filter_map(|span| {
            let statement = span.text(sql);
            if statement.len() > 16 * 1024 {
                return None;
            }
            let Some(tokens) = tokens(statement, dialect) else {
                return Some(span.range.start);
            };
            let first = tokens.first().map(keyword);
            (matches!(
                first,
                Some(Keyword::SELECT | Keyword::INSERT | Keyword::UPDATE | Keyword::DELETE)
            ) && parse_statement(statement, dialect).is_none())
            .then_some(span.range.start)
        })
        .take(32)
        .collect()
}

#[must_use]
pub fn quote_identifier(name: &str, dialect: Dialect) -> String {
    let mut chars = name.chars();
    let simple = chars
        .next()
        .is_some_and(|ch| ch.is_ascii_lowercase() || ch == '_')
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_');
    if simple
        && matches!(tokens(name, dialect).as_deref(), Some([token]) if keyword(token) == Keyword::NoKeyword)
    {
        return name.into();
    }
    let quote = if dialect == Dialect::Mysql { '`' } else { '"' };
    format!(
        "{quote}{}{quote}",
        name.replace(quote, &format!("{quote}{quote}"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_recognizes_aliases_and_schemas_in_incomplete_queries() {
        let sql = "SELECT p.na FROM app.people AS p JOIN app.addresses AS a ON a.person = p.id";
        let context = cursor_context(sql, 11, Dialect::Postgres).expect("cursor");
        assert_eq!(context.prefix, "na");
        assert_eq!(
            context.target,
            CompletionTarget::Column {
                qualifier: Some("p".into())
            }
        );
        assert_eq!(context.relations[1].alias.as_deref(), Some("a"));
        let sql = "SELECT * FROM app.";
        let context = cursor_context(sql, sql.len(), Dialect::Postgres).expect("cursor");
        assert_eq!(
            context.target,
            CompletionTarget::Relation {
                namespace: Some("app".into())
            }
        );
    }
}
