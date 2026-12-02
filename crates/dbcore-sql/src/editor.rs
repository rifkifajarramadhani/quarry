//! SQL editor context from the dialect tokenizer. Incomplete statements need
//! completion before they can be parsed as full SQL.

use std::ops::Range;

use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, Tokenizer, Word};

use crate::classify::{parse_statement, parser_dialect};
use crate::{Dialect, split_statements};

const MAX_RELATIONS: usize = 12;
const MAX_PARENT_SCOPES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationRef {
    pub namespace: Option<String>,
    pub name: String,
    pub alias: Option<String>,
}

impl RelationRef {
    #[must_use]
    pub fn matches_qualifier(&self, qualifier: &str, dialect: Dialect) -> bool {
        let name = self.alias.as_deref().unwrap_or(&self.name);
        if dialect == Dialect::Postgres {
            // The tokenizer already folds unquoted PostgreSQL identifiers.
            name == qualifier
        } else {
            name.eq_ignore_ascii_case(qualifier)
        }
    }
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
    let scope = query_scope(&tokens_full, tokens_before.len());
    let relation_starts = relation_starts(&tokens_full[scope.clone()]);
    let anchor = tokens_before.len().saturating_sub(scope.start);
    let starts_relation = |index| relation_starts.contains(&index);
    let target = match tokens_before.as_slice() {
        _ if starts_relation(anchor) => CompletionTarget::Relation { namespace: None },
        [.., Token::Word(namespace), Token::Period]
            if anchor.checked_sub(2).is_some_and(starts_relation) =>
        {
            CompletionTarget::Relation {
                namespace: Some(identifier(namespace, dialect)),
            }
        }
        [.., Token::Word(qualifier), Token::Period] => CompletionTarget::Column {
            qualifier: Some(identifier(qualifier, dialect)),
        },
        _ => CompletionTarget::Column { qualifier: None },
    };
    let mut relations: Vec<_> = relation_starts
        .into_iter()
        .filter_map(|index| relation_at(&tokens_full[scope.start + index..scope.end], dialect))
        .take(MAX_RELATIONS)
        .collect();
    if let CompletionTarget::Column {
        qualifier: Some(qualifier),
    } = &target
        && !relations
            .iter()
            .any(|relation| relation.matches_qualifier(qualifier, dialect))
        && let Some(outer) = outer_relation(&tokens_full, scope, qualifier, dialect)
    {
        relations.push(outer);
    }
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

fn query_scope(tokens: &[Token], anchor: usize) -> Range<usize> {
    let mut parens = Vec::new();
    let begins_query = |open: usize| {
        tokens.get(open + 1).is_some_and(|token| {
            matches!(
                keyword(token),
                Keyword::SELECT | Keyword::WITH | Keyword::VALUES
            )
        })
    };
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::LParen => parens.push(index),
            Token::RParen => {
                if let Some(open) = parens.pop()
                    && open < anchor
                    && anchor <= index
                    && begins_query(open)
                {
                    return open + 1..index;
                }
            }
            _ => {}
        }
    }
    let start = parens
        .into_iter()
        .rev()
        .find(|&open| open < anchor && begins_query(open));
    start.map_or(0, |open| open + 1)..tokens.len()
}

fn outer_relation(
    tokens: &[Token],
    mut inner: Range<usize>,
    qualifier: &str,
    dialect: Dialect,
) -> Option<RelationRef> {
    for _ in 0..MAX_PARENT_SCOPES {
        let open = inner.start.checked_sub(1)?;
        let parent = query_scope(tokens, open);
        let parent_tokens = &tokens[parent.clone()];
        let starts = relation_starts(parent_tokens);
        let opening = open - parent.start;
        let before_open = opening
            .checked_sub(1)
            .map(|index| keyword(&parent_tokens[index]));
        // A plain derived table or CTE cannot use bindings from its parent.
        if starts.contains(&opening)
            || matches!(before_open, Some(Keyword::AS | Keyword::MATERIALIZED))
        {
            return None;
        }
        let visible_end = if before_open == Some(Keyword::LATERAL) {
            opening
        } else {
            parent_tokens.len()
        };
        if let Some(relation) = starts
            .into_iter()
            .filter(|&start| start < visible_end)
            .filter_map(|start| relation_at(&parent_tokens[start..], dialect))
            .find(|relation| relation.matches_qualifier(qualifier, dialect))
        {
            return Some(relation);
        }
        inner = parent;
    }
    None
}

fn relation_starts(tokens: &[Token]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut depth = 0usize;
    let mut from_clause = false;
    for (index, token) in tokens.iter().enumerate() {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if depth != 0 => {}
            Token::Comma if from_clause => starts.push(index + 1),
            _ => match keyword(token) {
                Keyword::FROM if index > 0 && keyword(&tokens[index - 1]) == Keyword::DISTINCT => {}
                Keyword::FROM | Keyword::JOIN => {
                    from_clause = true;
                    starts.push(index + 1);
                }
                Keyword::UPDATE | Keyword::INTO => starts.push(index + 1),
                Keyword::WHERE
                | Keyword::GROUP
                | Keyword::HAVING
                | Keyword::WINDOW
                | Keyword::QUALIFY
                | Keyword::ORDER
                | Keyword::LIMIT
                | Keyword::OFFSET
                | Keyword::FETCH
                | Keyword::FOR
                | Keyword::UNION
                | Keyword::EXCEPT
                | Keyword::INTERSECT
                | Keyword::RETURNING => from_clause = false,
                _ => {}
            },
        }
    }
    starts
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

    #[test]
    fn completion_uses_the_cursor_query_and_comma_separated_relations() {
        let sql = "SELECT b.id FROM alpha a, beta b WHERE EXISTS (SELECT i.id FROM inner_table i)";
        let outer = cursor_context(sql, 10, Dialect::Postgres).expect("outer cursor");
        let inner = cursor_context(
            sql,
            sql.find("i.id").expect("inner column") + 2,
            Dialect::Postgres,
        )
        .expect("inner cursor");
        assert_eq!(
            outer
                .relations
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "beta"]
        );
        assert_eq!(
            inner
                .relations
                .iter()
                .map(|r| r.name.as_str())
                .collect::<Vec<_>>(),
            ["inner_table"]
        );

        let sql = "SELECT coalesce(a, b) FROM alpha, other.";
        let context = cursor_context(sql, sql.len(), Dialect::Postgres).expect("cursor");
        assert_eq!(
            context.target,
            CompletionTarget::Relation {
                namespace: Some("other".into())
            }
        );
    }

    #[test]
    fn qualified_completion_sees_visible_outer_aliases() {
        for (sql, expected) in [
            (
                "SELECT 1 FROM outer_table o WHERE EXISTS (SELECT o.id FROM inner_table i)",
                true,
            ),
            (
                "SELECT 1 FROM outer_table o WHERE EXISTS (SELECT o.id FROM inner_table o)",
                false,
            ),
            (
                "SELECT 1 FROM outer_table o, (SELECT o.id FROM inner_table i) AS derived",
                false,
            ),
        ] {
            let cursor = sql.find("o.id").expect("qualified column") + 2;
            let context = cursor_context(sql, cursor, Dialect::Postgres).expect("cursor");
            assert_eq!(
                context.relations.iter().any(|r| r.name == "outer_table"),
                expected,
                "{sql}"
            );
        }
    }
}
