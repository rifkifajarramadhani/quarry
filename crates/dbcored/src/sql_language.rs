//! LSP document state and bounded metadata cache. Catalog queries always use
//! SessionManager's metadata connection, separate from the query actor.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use dbcore_domain::{IntrospectQuery, SchemaNode, SchemaNodeKind as Kind};
use dbcore_engine::{SessionId, SessionManager};
use dbcore_protocol::DriverName;
use dbcore_protocol::editor::{
    CompletionItem, Diagnostic, DocumentBinding, DocumentPositionParams, Hover, MarkupContent,
    Position, PublishDiagnosticsParams, Range,
};
use dbcore_sql::editor::{
    CompletionTarget, CursorContext, RelationRef, cursor_context, quote_identifier, syntax_errors,
};
use dbcore_sql::offsets::{byte_to_utf16, utf16_to_byte};
use dbcore_sql::{Dialect, statement_at};
use tokio::sync::{Semaphore, watch};

const MAX_DOCUMENTS: usize = 128;
const MAX_DOCUMENT_BYTES: usize = 512 * 1024;
const MAX_PATHS: usize = 128;
const MAX_NODES: usize = 2_048;
const MAX_SUGGESTIONS: usize = 200;
const CACHE_TTL: Duration = Duration::from_secs(60);
const COLD_WAIT: Duration = Duration::from_millis(175);
const MAX_NAMESPACES: usize = 8;

type Nodes = Arc<[SchemaNode]>;
type CatalogResponse = watch::Receiver<Option<Nodes>>;
type CatalogKey = (SessionId, IntrospectQuery);

#[derive(Debug)]
pub struct SqlLanguage {
    loads: Arc<Semaphore>,
    documents: Mutex<HashMap<String, Document>>,
    bindings: Mutex<HashMap<String, DocumentBinding>>,
    cache: Mutex<HashMap<CatalogKey, CachedPath>>,
}

#[derive(Debug, Clone)]
struct Document {
    text: Arc<str>,
    version: i32,
}

#[derive(Debug)]
struct CachedPath {
    loaded: CatalogResponse,
    started: Instant,
}

impl Default for SqlLanguage {
    fn default() -> Self {
        Self {
            loads: Arc::new(Semaphore::new(16)),
            documents: Mutex::default(),
            bindings: Mutex::default(),
            cache: Mutex::default(),
        }
    }
}

impl SqlLanguage {
    pub fn update(
        &self,
        uri: &str,
        version: i32,
        text: String,
    ) -> Option<PublishDiagnosticsParams> {
        let mut documents = lock(&self.documents);
        if documents.get(uri).is_some_and(|doc| doc.version > version) {
            return None;
        }
        if text.len() > MAX_DOCUMENT_BYTES {
            documents.remove(uri);
            return Some(PublishDiagnosticsParams {
                uri: uri.into(),
                version,
                diagnostics: Vec::new(),
            });
        }
        if !documents.contains_key(uri) && documents.len() >= MAX_DOCUMENTS {
            return None;
        }
        let document = Document {
            text: text.into(),
            version,
        };
        documents.insert(uri.into(), document.clone());
        drop(documents);
        Some(self.diagnostics(uri, &document))
    }

    pub fn bind(
        &self,
        uri: &str,
        binding: Option<DocumentBinding>,
    ) -> Option<PublishDiagnosticsParams> {
        let mut bindings = lock(&self.bindings);
        if let Some(binding) = binding {
            if bindings.contains_key(uri) || bindings.len() < MAX_DOCUMENTS {
                bindings.insert(uri.into(), binding);
            }
        } else {
            bindings.remove(uri);
        }
        drop(bindings);
        let document = lock(&self.documents).get(uri).cloned()?;
        Some(self.diagnostics(uri, &document))
    }

    pub fn close(&self, uri: String) -> Option<PublishDiagnosticsParams> {
        lock(&self.bindings).remove(&uri);
        let document = lock(&self.documents).remove(&uri)?;
        Some(PublishDiagnosticsParams {
            uri,
            version: document.version,
            diagnostics: Vec::new(),
        })
    }

    pub fn refresh(&self, session: &SessionId) {
        lock(&self.cache).retain(|(id, _), _| id != session);
    }

    fn diagnostics(&self, uri: &str, document: &Document) -> PublishDiagnosticsParams {
        let binding = lock(&self.bindings).get(uri).cloned();
        let diagnostics = if let Some(binding) = binding {
            // Bound diagnostics work with local SQL text even before connecting.
            let text = if document.text.len() <= 64 * 1024 {
                &document.text
            } else {
                ""
            };
            syntax_errors(text, dialect(binding.driver))
                .into_iter()
                .map(|offset| {
                    diagnostic(
                        position_at(&document.text, offset),
                        2,
                        "Quarry could not parse this SQL statement.",
                    )
                })
                .collect()
        } else if document.text.trim().is_empty() {
            Vec::new()
        } else {
            vec![diagnostic(
                Position {
                    line: 0,
                    character: 0,
                },
                3,
                "Select a Quarry connection for this SQL editor.",
            )]
        };
        PublishDiagnosticsParams {
            uri: uri.into(),
            version: document.version,
            diagnostics,
        }
    }

    pub async fn complete(
        &self,
        engine: &Arc<SessionManager>,
        params: DocumentPositionParams,
    ) -> Vec<CompletionItem> {
        let Some((context, binding)) = self.context(params) else {
            return Vec::new();
        };
        let dialect = binding
            .as_ref()
            .map_or(Dialect::Sqlite, |binding| dialect(binding.driver));
        let mut items = if let Some(binding) = &binding {
            tokio::time::timeout(COLD_WAIT, self.complete_catalog(engine, binding, &context))
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if matches!(context.target, CompletionTarget::Column { qualifier: None }) {
            items.extend(
                keywords(dialect)
                    .filter(|label| starts_with(label, &context.prefix))
                    .map(|label| CompletionItem {
                        label: label.into(),
                        kind: 14,
                        detail: None,
                        insert_text: label.into(),
                    }),
            );
        }
        let mut seen = HashSet::new();
        items.retain(|item| seen.insert((item.kind, item.insert_text.clone())));
        items.truncate(MAX_SUGGESTIONS);
        items
    }

    async fn complete_catalog(
        &self,
        engine: &Arc<SessionManager>,
        binding: &DocumentBinding,
        context: &CursorContext,
    ) -> Vec<CompletionItem> {
        let Some(session) = binding.session_id.clone().map(SessionId::from) else {
            return Vec::new();
        };
        let dialect = dialect(binding.driver);
        match &context.target {
            CompletionTarget::Relation { namespace } => {
                if dialect == Dialect::Sqlite {
                    let nodes = self.nodes(engine, &session, &[]).await;
                    return relations(&nodes, &context.prefix, dialect, None);
                }
                if let Some(namespace) = namespace {
                    let nodes = self
                        .nodes(engine, &session, std::slice::from_ref(namespace))
                        .await;
                    return relations(&nodes, &context.prefix, dialect, None);
                }
                let namespaces = self.namespaces(engine, &session, binding).await;
                let mut items = namespaces
                    .iter()
                    .filter(|namespace| starts_with(namespace, &context.prefix))
                    .map(|namespace| item(namespace, 9, None, dialect, None))
                    .collect::<Vec<_>>();
                for namespace in namespaces.iter().take(MAX_NAMESPACES) {
                    let nodes = self
                        .nodes(engine, &session, std::slice::from_ref(namespace))
                        .await;
                    let qualifier = (default_namespace(binding) != Some(namespace.as_str()))
                        .then_some(namespace.as_str());
                    items.extend(relations(&nodes, &context.prefix, dialect, qualifier));
                    if items.len() >= MAX_SUGGESTIONS {
                        break;
                    }
                }
                items
            }
            CompletionTarget::Column { qualifier } => {
                let mut items = Vec::new();
                for relation in
                    matching_relations(&context.relations, qualifier.as_deref(), dialect)
                {
                    let nodes = self.columns(engine, &session, binding, relation).await;
                    items.extend(
                        nodes
                            .iter()
                            .filter(|node| {
                                node.kind == Kind::Column
                                    && starts_with(&node.name, &context.prefix)
                            })
                            .map(|node| {
                                item(&node.name, 5, Some(column_detail(node)), dialect, None)
                            }),
                    );
                    if items.len() >= MAX_SUGGESTIONS {
                        break;
                    }
                }
                items
            }
        }
    }

    pub async fn hover(
        &self,
        engine: &Arc<SessionManager>,
        params: DocumentPositionParams,
    ) -> Option<Hover> {
        let (context, binding) = self.context(params)?;
        let binding = binding?;
        let session = SessionId::from(binding.session_id.clone()?);
        let CompletionTarget::Column { qualifier } = &context.target else {
            return None;
        };
        if context.word.is_empty() {
            return None;
        }
        let detail = tokio::time::timeout(COLD_WAIT, async {
            let mut matches = Vec::new();
            for relation in matching_relations(
                &context.relations,
                qualifier.as_deref(),
                dialect(binding.driver),
            ) {
                let nodes = self.columns(engine, &session, &binding, relation).await;
                let Some(column) = nodes.iter().find(|node| {
                    node.kind == Kind::Column && node.name.eq_ignore_ascii_case(&context.word)
                }) else {
                    continue;
                };
                let mut detail = format!(
                    "{}.{}\n{}",
                    relation.name,
                    column.name,
                    column_detail(column)
                );
                for fk in nodes.iter().filter(|node| node.kind == Kind::ForeignKey) {
                    if let Some(target) = fk
                        .detail
                        .as_deref()
                        .and_then(|detail| fk_target(detail, &column.name))
                    {
                        detail.push_str("\nReferences ");
                        detail.push_str(target);
                    }
                }
                matches.push(detail);
            }
            if matches.len() == 1 {
                matches.pop()
            } else {
                None
            }
        })
        .await
        .ok()??;
        Some(Hover {
            contents: MarkupContent {
                kind: "plaintext",
                value: detail,
            },
        })
    }

    fn context(
        &self,
        params: DocumentPositionParams,
    ) -> Option<(CursorContext, Option<DocumentBinding>)> {
        let uri = params.text_document.uri;
        let document = lock(&self.documents).get(&uri).cloned()?;
        let binding = lock(&self.bindings).get(&uri).cloned();
        let dialect = binding
            .as_ref()
            .map_or(Dialect::Sqlite, |binding| dialect(binding.driver));
        let cursor = offset_at(&document.text, params.position)?;
        let context = if let Some(span) = statement_at(&document.text, cursor, dialect)
            && span.range.start <= cursor
            && (cursor <= span.range.end
                || (cursor <= span.extent.end
                    && document.text[span.range.end..cursor]
                        .chars()
                        .all(char::is_whitespace)))
        {
            let end = span.range.end.max(cursor);
            let text = document.text.get(span.range.start..end)?;
            if text.len() > 64 * 1024 {
                return None;
            }
            cursor_context(text, cursor - span.range.start, dialect)?
        } else {
            cursor_context("", 0, dialect)?
        };
        Some((context, binding))
    }

    async fn namespaces(
        &self,
        engine: &Arc<SessionManager>,
        session: &SessionId,
        binding: &DocumentBinding,
    ) -> Vec<String> {
        let mut names = default_namespace(binding)
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let nodes = self.nodes(engine, session, &[]).await;
        names.extend(
            nodes
                .iter()
                .filter(|node| {
                    matches!(node.kind, Kind::Database | Kind::Schema)
                        && default_namespace(binding) != Some(node.name.as_str())
                        && !matches!(
                            node.name.as_str(),
                            "information_schema" | "mysql" | "sys" | "performance_schema"
                        )
                })
                .map(|node| node.name.clone()),
        );
        if binding.driver == DriverName::Postgres {
            let search_path = engine.schema_search_path(session);
            let rank: HashMap<_, _> = search_path.iter().map(String::as_str).zip(0..).collect();
            names.sort_by_key(|name| rank.get(name.as_str()).copied().unwrap_or(usize::MAX));
        }
        names
    }

    async fn columns(
        &self,
        engine: &Arc<SessionManager>,
        session: &SessionId,
        binding: &DocumentBinding,
        relation: &RelationRef,
    ) -> Nodes {
        if dialect(binding.driver) == Dialect::Sqlite {
            return self
                .nodes(engine, session, std::slice::from_ref(&relation.name))
                .await;
        }
        if let Some(namespace) = &relation.namespace {
            return self
                .nodes(engine, session, &[namespace.clone(), relation.name.clone()])
                .await;
        }
        if binding.driver == DriverName::Postgres {
            let schemas = engine.schema_search_path(session);
            if schemas.is_empty() {
                return Arc::default();
            }
            return self
                .catalog_nodes(
                    engine,
                    session,
                    IntrospectQuery::RelationInSearchPath {
                        name: relation.name.clone(),
                        schemas,
                    },
                )
                .await;
        }
        for namespace in self
            .namespaces(engine, session, binding)
            .await
            .into_iter()
            .take(MAX_NAMESPACES)
        {
            let nodes = self
                .nodes(engine, session, &[namespace, relation.name.clone()])
                .await;
            if !nodes.is_empty() {
                return nodes;
            }
        }
        Arc::from([])
    }

    async fn nodes(
        &self,
        engine: &Arc<SessionManager>,
        session: &SessionId,
        path: &[String],
    ) -> Nodes {
        self.catalog_nodes(engine, session, IntrospectQuery::Path(path.to_vec()))
            .await
    }

    async fn catalog_nodes(
        &self,
        engine: &Arc<SessionManager>,
        session: &SessionId,
        query: IntrospectQuery,
    ) -> Nodes {
        let mut loaded = self.start_catalog_load(engine, session, query);
        let result = loaded.wait_for(Option::is_some).await;
        result
            .ok()
            .and_then(|nodes| nodes.clone())
            .unwrap_or_else(|| Arc::from([]))
    }

    fn start_catalog_load(
        &self,
        engine: &Arc<SessionManager>,
        session: &SessionId,
        query: IntrospectQuery,
    ) -> CatalogResponse {
        let mut cache = lock(&self.cache);
        let now = Instant::now();
        cache.retain(|_, entry| {
            let ttl = if entry.loaded.has_changed().is_err() && entry.loaded.borrow().is_none() {
                Duration::from_secs(2)
            } else {
                CACHE_TTL
            };
            now.duration_since(entry.started) < ttl
        });
        let key = (session.clone(), query.clone());
        if let Some(entry) = cache.get(&key) {
            return entry.loaded.clone();
        }
        if cache.len() >= MAX_PATHS
            && let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.started)
                .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest);
        }
        let (send, loaded) = watch::channel(None);
        let Ok(permit) = self.loads.clone().try_acquire_owned() else {
            return loaded;
        };

        cache.insert(
            key,
            CachedPath {
                loaded: loaded.clone(),
                started: now,
            },
        );
        let (engine, session) = (engine.clone(), session.clone());
        tokio::spawn(async move {
            let _permit = permit;
            if let Ok(mut nodes) = engine.introspect(&session, query).await {
                nodes.retain(|node| {
                    node.name.len() <= 256
                        && node
                            .detail
                            .as_ref()
                            .is_none_or(|detail| detail.len() <= 2048)
                });
                nodes.truncate(MAX_NODES);
                send.send_replace(Some(nodes.into()));
            }
        });
        loaded
    }
}

fn relations(
    nodes: &[SchemaNode],
    prefix: &str,
    dialect: Dialect,
    qualifier: Option<&str>,
) -> Vec<CompletionItem> {
    nodes
        .iter()
        .filter(|node| {
            matches!(node.kind, Kind::Table | Kind::View) && starts_with(&node.name, prefix)
        })
        .take(MAX_SUGGESTIONS)
        .map(|node| {
            item(
                &node.name,
                if node.kind == Kind::View { 18 } else { 7 },
                qualifier.map(str::to_owned),
                dialect,
                qualifier,
            )
        })
        .collect()
}

fn item(
    label: &str,
    kind: u8,
    detail: Option<String>,
    dialect: Dialect,
    qualifier: Option<&str>,
) -> CompletionItem {
    let name = quote_identifier(label, dialect);
    CompletionItem {
        label: label.into(),
        kind,
        detail,
        insert_text: qualifier.map_or_else(
            || name.clone(),
            |prefix| format!("{}.{name}", quote_identifier(prefix, dialect)),
        ),
    }
}

fn matching_relations<'a>(
    relations: &'a [RelationRef],
    qualifier: Option<&'a str>,
    dialect: Dialect,
) -> impl Iterator<Item = &'a RelationRef> {
    relations.iter().filter(move |relation| {
        qualifier.is_none_or(|name| relation.matches_qualifier(name, dialect))
    })
}

fn starts_with(label: &str, prefix: &str) -> bool {
    label
        .get(..prefix.len())
        .is_some_and(|part| part.eq_ignore_ascii_case(prefix))
}

fn column_detail(column: &SchemaNode) -> String {
    let detail = column.detail.as_deref().unwrap_or("Type unavailable");
    if detail.ends_with("NOT NULL") || detail.ends_with("NOT NULL PRIMARY KEY") {
        detail.into()
    } else {
        format!("{detail} · nullable or unspecified")
    }
}

fn fk_target<'a>(detail: &'a str, column: &str) -> Option<&'a str> {
    let (source, target) = detail
        .strip_prefix("FOREIGN KEY (")?
        .split_once(") REFERENCES ")?;
    source
        .split(',')
        .any(|name| name.trim().trim_matches('"') == column)
        .then_some(target)
}

fn default_namespace(binding: &DocumentBinding) -> Option<&str> {
    match binding.driver {
        DriverName::Mysql => binding.database.as_deref(),
        DriverName::Postgres | DriverName::Sqlite => None,
    }
}

const fn dialect(driver: DriverName) -> Dialect {
    match driver {
        DriverName::Sqlite => Dialect::Sqlite,
        DriverName::Postgres => Dialect::Postgres,
        DriverName::Mysql => Dialect::Mysql,
    }
}

fn keywords(dialect: Dialect) -> impl Iterator<Item = &'static str> {
    let shared = [
        "SELECT",
        "FROM",
        "JOIN",
        "LEFT JOIN",
        "WHERE",
        "GROUP BY",
        "HAVING",
        "ORDER BY",
        "LIMIT",
        "OFFSET",
        "DISTINCT",
        "WITH",
        "UNION ALL",
        "INSERT INTO",
        "UPDATE",
        "DELETE FROM",
        "CREATE TABLE",
        "CASE",
        "NULL",
    ];
    let extra = match dialect {
        Dialect::Sqlite => ["PRAGMA", "RETURNING", "ATTACH DATABASE"],
        Dialect::Postgres => ["ILIKE", "RETURNING", "ON CONFLICT"],
        Dialect::Mysql => ["SHOW", "ON DUPLICATE KEY UPDATE", "REPLACE INTO"],
        Dialect::Mssql => ["TOP", "OUTPUT", "MERGE"],
    };
    shared.into_iter().chain(extra)
}

fn offset_at(text: &str, position: Position) -> Option<usize> {
    let line = usize::try_from(position.line).ok()?;
    let offset = text.match_indices('\n').map(|(offset, _)| offset + 1);
    let start = std::iter::once(0).chain(offset).nth(line)?;
    let content = text[start..].split('\n').next()?.trim_end_matches('\r');
    Some(start + utf16_to_byte(content, usize::try_from(position.character).ok()?)?)
}

fn position_at(text: &str, byte: usize) -> Position {
    let prefix = &text[..byte];
    let line = prefix.bytes().filter(|byte| *byte == b'\n').count();
    let tail = prefix.rsplit('\n').next().unwrap_or_default();
    Position {
        line: line as u32,
        character: byte_to_utf16(tail, tail.len()).unwrap_or_default() as u32,
    }
}

fn diagnostic(start: Position, severity: u8, message: &'static str) -> Diagnostic {
    Diagnostic {
        range: Range {
            start,
            end: Position {
                line: start.line,
                character: start.character.saturating_add(1),
            },
        },
        severity,
        source: "Quarry",
        message,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
