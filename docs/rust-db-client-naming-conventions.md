# Rust Naming Conventions & Architecture Guide
**Target Project:** Rust-Based VS Code Database Client Extension
**Standards:** RFC 430, Rust API Guidelines, and Production Monorepo Practices

---

## 1. General Rust Casing Reference

The Rust compiler enforces casing rules by default via built-in lints (`non_snake_case`, `non_camel_case_types`, `non_upper_case_globals`).

| Construct | Convention | Example | Notes |
| :--- | :--- | :--- | :--- |
| **Package / Crate (`Cargo.toml`)** | `kebab-case` | `db-core`, `db-drivers` | Imported as `db_core`, `db_drivers` in Rust code. |
| **Files & Modules** | `snake_case` | `rate_limiter.rs`, `mod auth` | Matches module name 1:1. |
| **Structs, Enums, Traits, Unions** | `UpperCamelCase` | `HttpClient`, `OrderStatus` | Acronyms count as one word (`Http`, not `HTTP`). |
| **Enum Variants** | `UpperCamelCase` | `Status::PendingApproval` | Do not repeat the enum name in the variant. |
| **Functions & Methods** | `snake_case` | `calculate_total`, `is_valid` | Use verbs or verb phrases. |
| **Local Variables & Parameters** | `snake_case` | `max_retries`, `user_id` | Prefix unused variables with `_` (e.g., `_ctx`). |
| **Constants & Statics** | `SCREAMING_SNAKE_CASE` | `MAX_CONNS`, `DEFAULT_TIMEOUT` | Applies to both `const` and `static`. |
| **Type Parameters (Generics)** | Concise `UpperCamelCase` | `T`, `E`, `R`, `Fut` | Single letter when generic; descriptive when constrained. |
| **Lifetimes** | Short `lowercase` | `'a`, `'de`, `'conn` | Use `'a` by default; name them when multiple lifetimes exist. |
| **Declarative Macros** | `snake_case!` | `vec!`, `sql_query!` | Procedural derive macros use `UpperCamelCase` (`#[derive(Serialize)]`). |

---

## 2. Semantic Naming Conventions

In production Rust, method names communicate **cost, ownership, and failure semantics** at the call site.

### Conversion Prefixes (`as_`, `to_`, `into_`)
*   **`as_`** — Free/cheap, borrowed-to-borrowed (`&self -> &U`). No allocation. Example: `str::as_bytes()`.
*   **`to_`** — Expensive, borrowed-to-owned (`&self -> U`), or `Copy` conversion. Usually allocates. Example: `str::to_lowercase()`.
*   **`into_`** — Variable cost, owned-to-owned (`self -> U`). Consumes `self`, often reusing its underlying buffer. Example: `String::into_bytes()`.

### Getters and Setters
*   **Drop the `get_` prefix** for direct field access: use `user.email()`, not `user.get_email()`.
*   **Reserve `get_`** for fallible lookups (returning `Option` or `Result`) or indexing into a collection (e.g., `map.get(&key)`).
*   **Use `set_`** for mutations: `config.set_timeout(dur)`.
*   **Use `_mut`** for mutable reference getters: `user.roles_mut()`.

### Constructors & Builders
*   **`new()`**: Primary infallible constructor.
*   **`try_new()`**: Fallible constructor returning `Result<Self, Error>`.
*   **`with_<param>()`**: Alternative constructors or builder-style configuration methods (e.g., `Client::with_timeout(dur)`).
*   **`from_<type>()`**: Conversions from another type when the `From` trait is not appropriate (e.g., `from_utf8`, `from_env`).

### Booleans & Iterators
*   **Predicates**: Prefix with `is_`, `has_`, `can_`, or `should_` (`is_empty()`, `has_expired()`).
*   **Iterators**: Expose the standard trio when wrapping collections:
    *   `iter(&self)` → yields `&T`
    *   `iter_mut(&mut self)` → yields `&mut T`
    *   `into_iter(self)` → yields `T`

### Error Types
*   Name the primary error enum **`Error`** inside its module (`auth::Error`, `storage::Error`) rather than stuttering (`auth::AuthError`).
*   When re-exporting at a crate root alongside other errors, alias or name it specifically (`pub use auth::Error as AuthError;` or `DbError`).

---

## 3. File & Module Layout

Prefer the **modern Rust 2018+ module layout** (`foo.rs` + `foo/`) over the legacy `foo/mod.rs` pattern to avoid having dozens of `mod.rs` tabs open in your editor.

```text
src/
├── main.rs
├── auth.rs          <-- declares `mod jwt; mod session;`
└── auth/
    ├── jwt.rs
    └── session.rs
```

---

## 4. VS Code Database Client Workspace Layout

> **Quarry note:** The tree below is a conceptual reference sketch. Quarry's authoritative workspace layout lives in [AGENTS.md](../AGENTS.md) and [rust-vscode-db-client-blueprint.md](rust-vscode-db-client-blueprint.md) (root Cargo workspace `crates/dbcore-*` + `dbcored`, with per-database driver crates and `extension/webview-grid/`). Likewise, Quarry deliberately keeps `DbConnection` (distinct from a multi-connection session), `ConnectConfig` (non-secret connection settings), and `introspect` (unified tree-level schema browsing).

Keep the VS Code extension (TypeScript), Webview (React), and Rust backend sidecar in a single monorepo so JSON-RPC contracts stay in sync. Split domain logic (`db-core`) from heavy driver/TLS dependencies (`db-drivers`) to keep compile times fast.

```text
my-db-extension/
├── extension/                  # TypeScript (VS Code Extension Host)
│   └── src/
├── webview/                    # React / UI (Result grid, query editor)
└── backend/                    # Rust Cargo Workspace
    ├── Cargo.toml
    └── crates/
        ├── db-core/            # Domain models, traits, errors (zero I/O)
        │   └── src/
        │       ├── lib.rs
        │       ├── connection.rs
        │       ├── query.rs
        │       ├── schema.rs   # Table, Column, Index, Constraint
        │       └── value.rs    # Unified CellValue enum
        ├── db-drivers/         # Concrete DB implementations
        │   └── src/
        │       ├── lib.rs
        │       ├── postgres.rs
        │       ├── mysql.rs
        │       └── sqlite.rs
        ├── db-rpc/             # JSON-RPC protocol types (DTOs)
        │   └── src/
        │       ├── lib.rs
        │       ├── requests.rs
        │       └── responses.rs
        └── db-server/          # Binary entry point (stdio loop, Tokio runtime)
            └── src/
                └── main.rs
```

---

## 5. Database Client Domain Conventions

### TypeScript ↔ Rust Boundary (`db-rpc`)
Keep Rust idiomatic (`snake_case`) and TypeScript idiomatic (`camelCase`). Handle translation automatically at the serialization boundary using `serde`:

```rust
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteQueryParams {
    pub connection_id: ConnectionId,
    pub sql: String,
    pub page_size: u32,
    pub cursor_token: Option<String>,
}
```

### Avoiding Driver & Stdlib Name Collisions
Database drivers (`sqlx`, `tokio-postgres`, `mysql_async`, `rusqlite`) heavily reuse generic names like `Error`, `Row`, `Value`, and `Connection`. Use explicit domain names in `db-core`:

| Avoid (Collides constantly) | Prefer in `db-core` | Why |
| :--- | :--- | :--- |
| `Value` | `CellValue` | Avoids clashing with `serde_json::Value` and driver value types. |
| `Row` | `ResultRow` or `DataRow` | Avoids clashing with `sqlx::Row` / `tokio_postgres::Row`. |
| `Connection` | `DbSession` or `ConnectionHandle` | Distinguishes managed state from raw driver sockets. |
| `Config` | `ConnectionProfile` | Matches user-facing saved connection profiles. |
| `Id` (raw `String`) | `ConnectionId(Uuid)`, `QueryId(Uuid)` | Newtype pattern prevents swapping IDs by mistake. |

### Method Naming for Database Operations
*   **`connect` / `disconnect`** — Connection lifecycle operations.
*   **`execute_query`** — Runs SQL and returns rows or affected row counts.
*   **`cancel_query(query_id: QueryId)`** — Explicitly supports cancelling long-running queries.
*   **`fetch_schemas` / `fetch_tables` / `fetch_columns`** — Use `fetch_*` (not `get_*`) to signal network I/O against the database.
*   **`cached_tables`** — Explicitly signal when data is returned from local metadata cache.

---

## 6. Reference Implementation (`db-core`)

```rust
use async_trait::async_trait;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId(pub Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QueryId(pub Uuid);

/// Unified cell representation across Postgres, MySQL, SQLite, etc.
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
    Json(serde_json::Value),
    Timestamp(String), // ISO-8601 for safe JS/TS serialization
}

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("connection failed: {0}")]
    ConnectionFailed(String),
    #[error("query cancelled")]
    Cancelled,
    #[error("syntax error at position {position:?}: {message}")]
    SyntaxError { message: String, position: Option<u32> },
}

#[async_trait]
pub trait DatabaseDriver: Send + Sync {
    async fn ping(&self) -> Result<(), DbError>;
    async fn execute_query(&self, query_id: QueryId, sql: &str) -> Result<QueryResult, DbError>;
    async fn cancel_query(&self, query_id: QueryId) -> Result<(), DbError>;
    async fn fetch_tables(&self, schema: &str) -> Result<Vec<TableMeta>, DbError>;
}
```

---

## 7. Production Pitfalls & CI Enforcement

### Critical Pitfalls to Catch Early
1.  **Password Leaks in Logs (`Debug`):** Never put a raw `password: String` inside `ConnectionProfile` with `#[derive(Debug)]`. Use `secrecy::SecretString` or implement `Debug` manually to print `"[REDACTED]"` so panics or trace logs never leak credentials into the VS Code Output channel.
2.  **64-bit Integers in JavaScript:** JavaScript `number` loses precision above `2^53 - 1` (`9,007,199,254,740,991`). Serialize large 64-bit integers (`BIGINT`, Snowflake IDs) as strings at the `db-rpc` boundary to prevent silent data corruption in the Webview.

### Automated Enforcement
Run Clippy in CI and pre-commit hooks to enforce both casing and semantic conventions automatically:

```bash
cargo clippy --all-targets -- -D warnings
```

Key lints to rely on:
*   `clippy::wrong_self_convention` — Catches semantic mismatches (e.g., an `into_*` method taking `&self` instead of `self`).
*   `clippy::module_name_repetitions` — Catches stuttering names like `auth::AuthError`.
