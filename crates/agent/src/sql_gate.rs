//! SQL gate for database targets (#722).
//!
//! Invariant 2 covers databases: a write to a database is a change of the
//! target. The POSIX allowlist means nothing to SQL, so a query is
//! classified by parsing it ([`sqlparser`], with the target engine's
//! dialect), never by matching words.
//!
//! Classes, from safest to most dangerous ([`SqlClass`]):
//!
//! - **read** — `SELECT` (CTEs and set operations included), `SHOW`,
//!   `DESCRIBE`/`EXPLAIN <table>` and `EXPLAIN` of any statement (without
//!   `ANALYZE`, which runs it). Auto-approved only where the confirm mode
//!   auto-approves read-only shell commands (`allowlist`, `never`).
//! - **write** — everything else: `INSERT`, `UPDATE … WHERE`, `DELETE …
//!   WHERE`, DDL, `COPY`, `CALL`, `SET`, transaction control. Confirmed in
//!   every mode, `never` and `allowlist` included.
//! - **destructive** — `DELETE`/`UPDATE` without `WHERE`, `DROP …`,
//!   `TRUNCATE`, `ALTER … DROP …`: confirmed in every mode, flagged and
//!   warned about as irreversible.
//!
//! The parse is conservative (fail closed):
//!
//! - text the parser rejects, an empty query and any statement kind not
//!   known to be read-only count as a write;
//! - several statements take the class of the most dangerous one;
//! - a "read" that changes state anyway is a write: a data-modifying CTE
//!   (`WITH d AS (DELETE … RETURNING …) SELECT …`), `SELECT … INTO`,
//!   `SELECT … FOR UPDATE`, `EXPLAIN ANALYZE` of a write;
//! - a function call is read-only only when it surely reaches a built-in
//!   without side effects; any other call — `pg_terminate_backend`,
//!   `nextval`, `set_config`, `sleep`, or one the user defined — makes the
//!   query a write:
//!   - **PostgreSQL** resolves an unqualified name through `search_path`
//!     and picks the best-typed overload, so a user function can stand in
//!     for `now()` or `lower(1)`. Only `pg_catalog.`-qualified calls of
//!     [`PG_READ_ONLY_FUNCTIONS`] are reads, plus the grammar forms nothing
//!     can override (`coalesce`, `nullif`, `greatest`, `least` and
//!     `CURRENT_DATE`-style keywords without parentheses). Quoted names keep
//!     their case (`"LOWER"` is not `lower`);
//!   - **MySQL/MariaDB**: built-in names take precedence over stored
//!     functions, which must be called qualified, so unqualified calls of
//!     [`MYSQL_READ_ONLY_FUNCTIONS`] are reads; a quoted or qualified name
//!     is a write, and so is `LAST_INSERT_ID(expr)` (it sets the value);
//! - a variable assignment (`@x := 1`) is a write;
//! - MariaDB executable comments (`/*M! … */`), which the parser skips, make
//!   the query a write.
//!
//! The list is compiled in and not configurable: it is a security boundary
//! under the confirmation gate, like the shell catalogs in
//! `filar_transport::readonly`.

use std::ops::ControlFlow;

use filar_core::{CommandConfirmMode, DbEngine};
use sqlparser::ast::{
    AlterTableOperation, BinaryOperator, Expr, FunctionArguments, ObjectName, ObjectNamePart, Query, Select, SetExpr, Statement,
    TableFactor, Visit, Visitor,
};
use sqlparser::dialect::{Dialect, MySqlDialect, PostgreSqlDialect};
use sqlparser::parser::Parser;

use crate::security::ConfirmDecision;

/// Upper bound on the query text the gate parses. A longer query is not
/// parsed at all and counts as a write: the parser's cost grows with the
/// input, and an agent has no business sending megabytes of SQL.
pub const MAX_SQL_CHARS: usize = 64 * 1024;

/// How dangerous a query is, from safest to most dangerous.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SqlClass {
    /// Reads only; no side effects.
    Read,
    /// Changes data, schema or session state, or its effect is unknown.
    Write,
    /// Destroys data with no way back.
    Destructive,
}

impl SqlClass {
    /// The class as shown in the feed and the export (Russian, like the
    /// other trace lines).
    pub fn label(self) -> &'static str {
        match self {
            SqlClass::Read => "чтение",
            SqlClass::Write => "запись",
            SqlClass::Destructive => "деструктив",
        }
    }
}

/// The gate's verdict on one query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlVerdict {
    /// The class of the most dangerous statement.
    pub class: SqlClass,
    /// Why the query is in that class, most dangerous first; empty for a
    /// plain read.
    pub reasons: Vec<String>,
    /// Statements recognised (0 when the text did not parse).
    pub statements: usize,
}

impl SqlVerdict {
    /// Whether the query destroys data with no way back.
    pub fn is_destructive(&self) -> bool {
        self.class == SqlClass::Destructive
    }

    /// What the gate does with the query in `mode`: a read follows the mode
    /// (auto-approved in `allowlist` and `never`); a write and a destructive
    /// query are put to the user in every mode.
    pub fn decision(&self, mode: CommandConfirmMode) -> ConfirmDecision {
        match self.class {
            SqlClass::Read => match mode {
                CommandConfirmMode::Never | CommandConfirmMode::Allowlist => {
                    ConfirmDecision::AutoApproved
                }
                CommandConfirmMode::Always | CommandConfirmMode::Explain => {
                    ConfirmDecision::NeedsConfirmation
                }
            },
            SqlClass::Write | SqlClass::Destructive => ConfirmDecision::NeedsConfirmation,
        }
    }

    /// The trace line for the feed, the session export and the audit
    /// journal: «SQL-гейт: <класс> (<причины>) — <цель>».
    pub fn trace(&self, target: &SqlTarget) -> String {
        let mut line = format!("{SQL_TRACE_PREFIX}{}", self.class.label());
        if !self.reasons.is_empty() {
            line.push_str(&format!(" ({})", self.reasons.join("; ")));
        }
        if self.is_destructive() {
            line.push_str(" — необратимо, нужно явное подтверждение");
        }
        line.push_str(&format!(" — {}", target.describe()));
        line
    }
}

/// The database a session's queries go to: what the gate, the arbiter and
/// the risk scorer are told about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlTarget {
    /// Engine; selects the parser dialect.
    pub engine: DbEngine,
    /// Database (schema on MySQL) the session works in.
    pub database: String,
    /// Connection description without secrets, e.g. `app@db1 via bastion`.
    pub info: String,
    /// The target's tags (for policies and context).
    pub tags: Vec<String>,
}

impl SqlTarget {
    /// One-line description for the arbiter, the risk scorer and the trace.
    pub fn describe(&self) -> String {
        let tags = if self.tags.is_empty() {
            "none".to_string()
        } else {
            self.tags.join(", ")
        };
        format!(
            "{} database {} ({}, tags: {tags})",
            self.engine.as_str(),
            self.database,
            self.info
        )
    }
}

/// PostgreSQL built-ins without side effects, read when called as
/// `pg_catalog.<name>(…)` (module docs).
pub const PG_READ_ONLY_FUNCTIONS: &[&str] = &[
    // Aggregates and window functions.
    "count", "sum", "avg", "min", "max", "array_agg", "string_agg", "json_agg", "jsonb_agg",
    "json_object_agg", "jsonb_object_agg", "bool_and", "bool_or", "every", "bit_and", "bit_or",
    "bit_xor", "stddev", "stddev_pop", "stddev_samp", "variance", "var_pop", "var_samp", "corr",
    "covar_pop", "covar_samp", "percentile_cont", "percentile_disc", "mode", "row_number", "rank",
    "dense_rank", "percent_rank", "cume_dist", "ntile", "lag", "lead", "first_value",
    "last_value", "nth_value",
    // Strings.
    "lower", "upper", "length", "char_length", "character_length", "octet_length", "bit_length",
    "substr", "substring", "ltrim", "rtrim", "btrim", "replace", "concat", "concat_ws", "left",
    "right", "lpad", "rpad", "repeat", "reverse", "strpos", "split_part", "regexp_replace",
    "regexp_matches", "regexp_match", "regexp_like", "regexp_substr", "regexp_instr",
    "regexp_split_to_array", "regexp_split_to_table", "initcap", "format", "to_char",
    "to_number", "translate", "ascii", "chr", "md5", "sha256", "sha512", "encode", "decode",
    "to_hex", "quote_ident", "quote_literal", "quote_nullable", "starts_with",
    "string_to_array", "array_to_string",
    // Dates and times.
    "now", "clock_timestamp", "statement_timestamp", "transaction_timestamp", "timeofday",
    "date_trunc", "date_part", "age", "make_date", "make_time", "make_timestamp",
    "make_timestamptz", "make_interval", "justify_days", "justify_hours", "justify_interval",
    "to_date", "to_timestamp",
    // Numbers.
    "abs", "ceil", "ceiling", "floor", "round", "trunc", "mod", "power", "sqrt", "cbrt", "exp",
    "ln", "log", "log10", "sign", "pi", "degrees", "radians", "sin", "cos", "tan", "asin", "acos",
    "atan", "atan2", "div", "width_bucket", "random",
    // JSON and arrays.
    "to_json", "to_jsonb", "row_to_json", "array_to_json", "json_build_object",
    "jsonb_build_object", "json_build_array", "jsonb_build_array", "json_extract_path",
    "jsonb_extract_path", "json_extract_path_text", "jsonb_extract_path_text",
    "json_array_length", "jsonb_array_length", "json_typeof", "jsonb_typeof", "jsonb_pretty",
    "json_object_keys", "jsonb_object_keys", "json_each", "jsonb_each", "json_each_text",
    "jsonb_each_text", "json_array_elements", "jsonb_array_elements", "json_array_elements_text",
    "jsonb_array_elements_text", "jsonb_path_query", "jsonb_path_exists", "array_length",
    "array_lower", "array_upper", "array_position", "array_positions", "cardinality", "unnest",
    "generate_series", "generate_subscripts",
    // Server and session information (reads only).
    "version", "current_schema", "current_schemas", "current_database", "current_setting",
    "pg_backend_pid", "pg_postmaster_start_time", "pg_conf_load_time", "pg_is_in_recovery",
    "pg_last_wal_receive_lsn", "pg_last_wal_replay_lsn", "pg_current_wal_lsn",
    "pg_wal_lsn_diff", "pg_last_xact_replay_timestamp", "pg_size_pretty", "pg_size_bytes",
    "pg_database_size", "pg_relation_size", "pg_total_relation_size", "pg_table_size",
    "pg_indexes_size", "pg_column_size", "pg_tablespace_size", "pg_get_viewdef",
    "pg_get_indexdef", "pg_get_constraintdef", "pg_get_functiondef", "pg_get_triggerdef",
    "pg_get_expr", "pg_get_userbyid", "pg_get_serial_sequence", "pg_typeof", "format_type",
    "obj_description", "col_description", "shobj_description", "has_table_privilege",
    "has_column_privilege", "has_schema_privilege", "has_database_privilege",
    "has_function_privilege", "pg_has_role", "pg_blocking_pids", "pg_table_is_visible",
    "to_regclass", "to_regtype", "to_regproc", "inet_server_addr", "inet_server_port",
    "inet_client_addr", "inet_client_port",
];

/// PostgreSQL grammar forms that look like calls but are not resolved
/// through `search_path`, so no user function can stand in for them.
const PG_GRAMMAR_CALLS: &[&str] = &["coalesce", "nullif", "greatest", "least"];

/// PostgreSQL keywords written without parentheses (`CURRENT_DATE`); the
/// grammar maps them to fixed catalog functions.
const PG_KEYWORD_VALUES: &[&str] = &[
    "current_date", "current_time", "current_timestamp", "localtime", "localtimestamp",
    "current_user", "session_user", "user", "current_role", "current_catalog", "current_schema",
    "system_user",
];

/// MySQL/MariaDB built-ins without side effects, read when called
/// unqualified (module docs). `last_insert_id` only without arguments.
pub const MYSQL_READ_ONLY_FUNCTIONS: &[&str] = &[
    // Aggregates and window functions.
    "count", "sum", "avg", "min", "max", "group_concat", "json_arrayagg", "json_objectagg",
    "bit_and", "bit_or", "bit_xor", "std", "stddev", "stddev_pop", "stddev_samp", "variance",
    "var_pop", "var_samp", "any_value", "row_number", "rank", "dense_rank", "percent_rank",
    "cume_dist", "ntile", "lag", "lead", "first_value", "last_value", "nth_value",
    // Conditionals.
    "coalesce", "nullif", "greatest", "least", "ifnull", "if", "isnull",
    // Strings.
    "lower", "upper", "lcase", "ucase", "length", "char_length", "character_length",
    "octet_length", "bit_length", "substr", "substring", "substring_index", "mid", "trim",
    "ltrim", "rtrim", "replace", "concat", "concat_ws", "left", "right", "lpad", "rpad",
    "repeat", "reverse", "position", "locate", "instr", "regexp_replace", "regexp_like",
    "regexp_substr", "regexp_instr", "format", "ascii", "char", "ord", "md5", "sha1", "sha2",
    "hex", "unhex", "to_base64", "from_base64", "field", "find_in_set", "elt", "space", "strcmp",
    "soundex", "quote",
    // Dates and times.
    "now", "current_date", "current_time", "current_timestamp", "localtime", "localtimestamp",
    "curdate", "curtime", "sysdate", "utc_timestamp", "utc_date", "utc_time", "unix_timestamp",
    "from_unixtime", "date_format", "str_to_date", "datediff", "timestampdiff", "timestampadd",
    "date_add", "date_sub", "adddate", "subdate", "dayofweek", "dayofmonth", "dayofyear",
    "dayname", "monthname", "year", "month", "day", "hour", "minute", "second", "week",
    "weekday", "weekofyear", "quarter", "last_day", "date", "time", "makedate", "maketime",
    "convert_tz", "time_format", "sec_to_time", "time_to_sec", "to_days", "from_days",
    // Numbers.
    "abs", "ceil", "ceiling", "floor", "round", "truncate", "mod", "power", "pow", "sqrt", "exp",
    "ln", "log", "log2", "log10", "sign", "pi", "degrees", "radians", "sin", "cos", "tan", "asin",
    "acos", "atan", "atan2", "rand", "crc32", "bit_count", "conv",
    // JSON.
    "json_extract", "json_unquote", "json_object", "json_array", "json_contains", "json_keys",
    "json_length", "json_valid", "json_type", "json_search", "json_pretty", "json_depth",
    // Server and session information (reads only).
    "version", "current_user", "session_user", "user", "system_user", "current_role",
    "database", "schema", "connection_id", "found_rows", "row_count", "last_insert_id",
    "inet_aton", "inet_ntoa", "inet6_aton", "inet6_ntoa", "is_ipv4", "is_ipv6", "uuid",
    "charset", "collation",
];

/// MySQL functions that read only when called without arguments; with one
/// they set session state (`LAST_INSERT_ID(expr)`).
const MYSQL_READ_ONLY_WITHOUT_ARGS: &[&str] = &["last_insert_id"];

/// Prefix of every trace line (shared with the audit journal, which keeps
/// the trace when it bounds a long explanation).
pub const SQL_TRACE_PREFIX: &str = "SQL-гейт: ";

/// Classify `sql` for a target of `engine`.
pub fn classify_sql(engine: DbEngine, sql: &str) -> SqlVerdict {
    if sql.chars().count() > MAX_SQL_CHARS {
        return SqlVerdict {
            class: SqlClass::Write,
            reasons: vec![format!(
                "запрос длиннее {MAX_SQL_CHARS} символов не разбирается — считается записью"
            )],
            statements: 0,
        };
    }
    if engine == DbEngine::Mysql && sql.contains("/*M!") {
        // MariaDB runs the body; the parser skips it as a comment.
        return SqlVerdict {
            class: SqlClass::Write,
            reasons: vec!["исполняемый комментарий MariaDB /*M! … */ — считается записью".into()],
            statements: 0,
        };
    }
    let dialect: Box<dyn Dialect> = match engine {
        DbEngine::Postgres => Box::new(PostgreSqlDialect {}),
        DbEngine::Mysql => Box::new(MySqlDialect {}),
    };
    let statements = match Parser::parse_sql(dialect.as_ref(), sql) {
        Ok(statements) => statements,
        Err(_) => {
            return SqlVerdict {
                class: SqlClass::Write,
                reasons: vec!["запрос не разобран — считается записью".into()],
                statements: 0,
            };
        }
    };
    if statements.is_empty() {
        return SqlVerdict {
            class: SqlClass::Write,
            reasons: vec!["не найдено ни одного оператора — считается записью".into()],
            statements: 0,
        };
    }
    let mut scan = Scan::new(engine);
    for statement in &statements {
        scan.top_level(statement);
    }
    let mut reasons = scan.reasons;
    // Most dangerous first, each reason once.
    reasons.sort_by_key(|r| std::cmp::Reverse(r.0));
    let mut seen = Vec::new();
    let reasons = reasons
        .into_iter()
        .filter_map(|(_, r)| {
            if seen.contains(&r) {
                None
            } else {
                seen.push(r.clone());
                Some(r)
            }
        })
        .collect();
    SqlVerdict {
        class: scan.class,
        reasons,
        statements: statements.len(),
    }
}

/// Whether `sql` would leave a transaction open when it ends (#724): a
/// `BEGIN`/`START TRANSACTION` with no plain `COMMIT` or full `ROLLBACK`
/// after it. `ROLLBACK TO <savepoint>` keeps it open, and `… AND CHAIN`
/// starts the next one. A database tab runs each call on its own; an open
/// transaction would hold its locks across calls, so such a query is
/// refused before it runs. Text over [`MAX_SQL_CHARS`] cannot be checked
/// and counts as open; other unparsable text is judged `false` — the gate
/// already treats it as a write that the user confirms.
pub fn leaves_transaction_open(engine: DbEngine, sql: &str) -> bool {
    if sql.chars().count() > MAX_SQL_CHARS {
        return true;
    }
    let dialect: Box<dyn Dialect> = match engine {
        DbEngine::Postgres => Box::new(PostgreSqlDialect {}),
        DbEngine::Mysql => Box::new(MySqlDialect {}),
    };
    let Ok(statements) = Parser::parse_sql(dialect.as_ref(), sql) else {
        return false;
    };
    let mut open = false;
    for statement in &statements {
        match statement {
            Statement::StartTransaction { .. } => open = true,
            Statement::Commit { chain, .. } => open = *chain,
            Statement::Rollback { chain, savepoint } => {
                // `ROLLBACK TO s` only rewinds; the transaction goes on.
                if savepoint.is_none() {
                    open = *chain;
                }
            }
            _ => {}
        }
    }
    open
}

/// Walks the parsed statements and keeps the most dangerous class seen.
struct Scan {
    engine: DbEngine,
    class: SqlClass,
    reasons: Vec<(SqlClass, String)>,
}

/// How a function is called, as far as the allowlist cares.
#[derive(Clone, Copy)]
enum CallForm {
    /// A keyword without parentheses (`CURRENT_DATE`).
    NoParens,
    /// `f()`.
    NoArgs,
    /// `f(…)` with arguments, or a table function.
    WithArgs,
}

impl Scan {
    fn new(engine: DbEngine) -> Self {
        Self {
            engine,
            class: SqlClass::Read,
            reasons: Vec::new(),
        }
    }

    fn raise(&mut self, class: SqlClass, reason: impl Into<String>) {
        if class > self.class {
            self.class = class;
        }
        if class > SqlClass::Read {
            self.reasons.push((class, reason.into()));
        }
    }

    /// One top-level statement: `EXPLAIN` without `ANALYZE` only reads the
    /// plan, so what it explains is not walked; everything else is walked
    /// whole, nested statements and expressions included.
    fn top_level(&mut self, statement: &Statement) {
        if let Statement::Explain {
            analyze,
            options,
            statement: inner,
            ..
        } = statement
        {
            let runs = *analyze
                || options.as_ref().is_some_and(|opts| {
                    opts.iter().any(|o| {
                        o.name.value.eq_ignore_ascii_case("analyze")
                            && !o
                                .arg
                                .as_ref()
                                .is_some_and(|a| a.to_string().eq_ignore_ascii_case("false"))
                    })
                });
            if runs {
                let _ = inner.visit(self);
            }
            return;
        }
        let _ = statement.visit(self);
    }

    fn check_function(&mut self, name: &ObjectName, form: CallForm) {
        // (name as the server sees it, was it quoted)
        let parts: Vec<(String, bool)> = name
            .0
            .iter()
            .map(|p| {
                let ident = match p {
                    ObjectNamePart::Identifier(ident) => ident,
                    ObjectNamePart::Function(f) => &f.name,
                };
                match ident.quote_style {
                    Some(_) => (ident.value.clone(), true),
                    None => (ident.value.to_ascii_lowercase(), false),
                }
            })
            .collect();
        let shown = parts.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(".");
        let read = match self.engine {
            DbEngine::Postgres => match parts.as_slice() {
                [(n, false)] => {
                    PG_GRAMMAR_CALLS.contains(&n.as_str())
                        || (matches!(form, CallForm::NoParens)
                            && PG_KEYWORD_VALUES.contains(&n.as_str()))
                }
                [(schema, _), (n, _)] => {
                    schema == "pg_catalog" && PG_READ_ONLY_FUNCTIONS.contains(&n.as_str())
                }
                _ => false,
            },
            DbEngine::Mysql => match parts.as_slice() {
                [(n, false)] => {
                    MYSQL_READ_ONLY_FUNCTIONS.contains(&n.as_str())
                        && !(MYSQL_READ_ONLY_WITHOUT_ARGS.contains(&n.as_str())
                            && matches!(form, CallForm::WithArgs))
                }
                _ => false,
            },
        };
        if read {
            return;
        }
        let reason = match (self.engine, parts.as_slice()) {
            (DbEngine::Postgres, [(_, false)]) => format!(
                "функция {shown}() без pg_catalog. может оказаться пользовательской (search_path, перегрузки)"
            ),
            _ => format!("функция {shown}() не из списка безопасных"),
        };
        self.raise(SqlClass::Write, reason);
    }
}

/// The class of a statement node by its own kind; what it contains is
/// walked separately.
fn statement_class(statement: &Statement) -> (SqlClass, Option<String>) {
    match statement {
        Statement::Query(_) | Statement::ExplainTable { .. } | Statement::Explain { .. } => {
            (SqlClass::Read, None)
        }
        Statement::Update(update) => {
            if update.selection.is_none() {
                (SqlClass::Destructive, Some("UPDATE без WHERE".into()))
            } else {
                (SqlClass::Write, Some("UPDATE".into()))
            }
        }
        Statement::Delete(delete) => {
            if delete.selection.is_none() {
                (SqlClass::Destructive, Some("DELETE без WHERE".into()))
            } else {
                (SqlClass::Write, Some("DELETE".into()))
            }
        }
        Statement::Truncate(_) => (SqlClass::Destructive, Some("TRUNCATE".into())),
        Statement::AlterTable(alter) => {
            if alter.operations.iter().any(alter_drops) {
                (SqlClass::Destructive, Some("ALTER … DROP".into()))
            } else {
                (SqlClass::Write, Some("ALTER TABLE".into()))
            }
        }
        other => {
            let kind = variant_name(other);
            if kind.starts_with("Show") {
                (SqlClass::Read, None)
            } else if kind.starts_with("Drop") {
                (SqlClass::Destructive, Some(sql_keyword(&kind)))
            } else {
                (SqlClass::Write, Some(sql_keyword(&kind)))
            }
        }
    }
}

/// Whether one `ALTER TABLE` operation drops something.
fn alter_drops(op: &AlterTableOperation) -> bool {
    variant_name(op).starts_with("Drop")
}

/// The enum variant name of `value` (`Insert`, `DropFunction`, …), read off
/// its `Debug` form. Used for the large `Show…`/`Drop…` families, where
/// matching each variant's shape would break on every parser upgrade; the
/// default for an unrecognised name is a write, so a renamed variant fails
/// closed.
fn variant_name<T: std::fmt::Debug>(value: &T) -> String {
    format!("{value:?}")
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// `DropFunction` → `DROP FUNCTION`, for the trace.
fn sql_keyword(variant: &str) -> String {
    let mut out = String::new();
    for (i, c) in variant.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push(' ');
        }
        out.push(c.to_ascii_uppercase());
    }
    out
}

impl Visitor for Scan {
    type Break = ();

    fn pre_visit_statement(&mut self, statement: &Statement) -> ControlFlow<()> {
        let (class, reason) = statement_class(statement);
        if let Some(reason) = reason {
            self.raise(class, reason);
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        if !query.locks.is_empty() {
            self.raise(SqlClass::Write, "SELECT … FOR UPDATE/SHARE блокирует строки");
        }
        // A data-modifying statement inside a query (a CTE body or a set
        // operand) is visited as a statement of its own.
        if matches!(
            query.body.as_ref(),
            SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) | SetExpr::Merge(_)
        ) {
            self.raise(SqlClass::Write, "изменяющий оператор внутри запроса");
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        if select.into.is_some() {
            self.raise(SqlClass::Write, "SELECT … INTO");
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
        match expr {
            Expr::Function(function) => {
                let form = match &function.args {
                    FunctionArguments::None => CallForm::NoParens,
                    FunctionArguments::List(list) if list.args.is_empty() => CallForm::NoArgs,
                    _ => CallForm::WithArgs,
                };
                self.check_function(&function.name, form);
            }
            Expr::BinaryOp {
                op: BinaryOperator::Assignment,
                ..
            } => self.raise(SqlClass::Write, "присваивание переменной (:=)"),
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        match factor {
            TableFactor::Table {
                name,
                args: Some(_),
                ..
            }
            | TableFactor::Function { name, .. } => self.check_function(name, CallForm::WithArgs),
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg(sql: &str) -> SqlVerdict {
        classify_sql(DbEngine::Postgres, sql)
    }

    fn my(sql: &str) -> SqlVerdict {
        classify_sql(DbEngine::Mysql, sql)
    }

    fn target() -> SqlTarget {
        SqlTarget {
            engine: DbEngine::Postgres,
            database: "shop".into(),
            info: "app@db1 via bastion".into(),
            tags: vec!["prod".into()],
        }
    }

    #[test]
    fn plain_reads_are_read() {
        for sql in [
            "SELECT 1",
            "select id, name from users where id = 1",
            "SELECT pg_catalog.count(*) FROM orders",
            "SELECT a FROM t UNION SELECT b FROM u",
            "WITH recent AS (SELECT * FROM orders WHERE created > CURRENT_TIMESTAMP - interval '1 day') \
             SELECT pg_catalog.count(*) FROM recent",
            "SHOW search_path",
            "EXPLAIN SELECT * FROM orders",
            "SELECT pg_catalog.pg_size_pretty(pg_catalog.pg_database_size(CURRENT_CATALOG))",
            "SELECT \"pg_catalog\".\"lower\"('A')",
            "SELECT coalesce(a, 0), nullif(b, 1), greatest(1, 2) FROM t",
            "SELECT CURRENT_DATE, CURRENT_USER",
            "SELECT * FROM pg_catalog.generate_series(1, 3)",
            "VALUES (1), (2)",
        ] {
            let v = pg(sql);
            assert_eq!(v.class, SqlClass::Read, "{sql}: {:?}", v.reasons);
            assert!(v.reasons.is_empty(), "{sql}: {:?}", v.reasons);
        }
        for sql in [
            "SHOW TABLES",
            "SHOW PROCESSLIST",
            "DESCRIBE users",
            "DESC users",
            "SHOW CREATE TABLE users",
            "SELECT IFNULL(a, 0), count(*), NOW() FROM t LIMIT 10",
            "SELECT LAST_INSERT_ID()",
            "SELECT @x",
        ] {
            let v = my(sql);
            assert_eq!(v.class, SqlClass::Read, "{sql}: {:?}", v.reasons);
        }
    }

    #[test]
    fn postgres_unqualified_calls_may_be_user_functions() {
        // search_path and overload resolution can pick a user function.
        for sql in [
            "SELECT count(*) FROM t",
            "SELECT now()",
            "SELECT lower(1)",
            "SELECT ifnull(1, 2)",
            "SELECT CURRENT_DATE()",
        ] {
            let v = pg(sql);
            assert_eq!(v.class, SqlClass::Write, "{sql}: {v:?}");
            assert!(v.reasons.iter().any(|r| r.contains("pg_catalog")), "{sql}: {v:?}");
        }
        // A quoted name is an ordinary function name, not the grammar form.
        assert_eq!(pg("SELECT \"coalesce\"(a, 0) FROM t").class, SqlClass::Write);
        // A quoted name keeps its case: "LOWER" is not lower.
        assert_eq!(pg("SELECT pg_catalog.\"LOWER\"('a')").class, SqlClass::Write);
        // Only the engine's own catalog is exempt.
        assert_eq!(pg("SELECT information_schema.count(*)").class, SqlClass::Write);
        assert_eq!(my("SELECT pg_catalog.lower('a')").class, SqlClass::Write);
    }

    #[test]
    fn mysql_quoted_or_qualified_calls_are_writes() {
        assert_eq!(my("SELECT `lower`('a')").class, SqlClass::Write);
        assert_eq!(my("SELECT shop.lower('a')").class, SqlClass::Write);
        // Not a MySQL built-in: may be a stored function of the database.
        assert_eq!(my("SELECT pg_size_pretty(1)").class, SqlClass::Write);
    }

    #[test]
    fn last_insert_id_with_an_argument_sets_state() {
        assert_eq!(my("SELECT LAST_INSERT_ID()").class, SqlClass::Read);
        assert_eq!(my("SELECT LAST_INSERT_ID(100)").class, SqlClass::Write);
    }

    #[test]
    fn variable_assignment_is_a_write() {
        let v = my("SELECT @x := 1");
        assert_eq!(v.class, SqlClass::Write, "{v:?}");
        assert!(v.reasons.iter().any(|r| r.contains(":=")));
        assert_eq!(my("SELECT id FROM t WHERE (@n := @n + 1) > 0").class, SqlClass::Write);
    }

    #[test]
    fn mariadb_executable_comment_is_a_write() {
        let v = my("SELECT * FROM users /*M! INTO OUTFILE '/tmp/users.tsv' */");
        assert_eq!(v.class, SqlClass::Write, "{v:?}");
        assert!(v.reasons[0].contains("/*M!"));
    }

    #[test]
    fn comments_do_not_change_a_read() {
        let v = pg("-- daily check\nSELECT /* id only */ id FROM users");
        assert_eq!(v.class, SqlClass::Read);
        let v = my("# check\nSELECT id FROM users -- trailing");
        assert_eq!(v.class, SqlClass::Read);
    }

    #[test]
    fn a_comment_does_not_hide_a_write_from_the_parser() {
        // MySQL runs the body of an executable comment.
        let v = my("SELECT 1 /*! ; DROP TABLE users */");
        assert_ne!(v.class, SqlClass::Read, "{v:?}");
    }

    #[test]
    fn writes_are_write() {
        for sql in [
            "INSERT INTO t (a) VALUES (1)",
            "UPDATE users SET name = 'x' WHERE id = 1",
            "DELETE FROM users WHERE id = 1",
            "CREATE TABLE t (id int)",
            "CREATE INDEX i ON t (a)",
            "ALTER TABLE t ADD COLUMN b int",
            "GRANT SELECT ON t TO bob",
            "SET statement_timeout = 0",
            "BEGIN",
            "COMMIT",
            "COPY t FROM STDIN",
            "VACUUM t",
        ] {
            let v = pg(sql);
            assert_eq!(v.class, SqlClass::Write, "{sql}: {v:?}");
            assert!(!v.reasons.is_empty(), "{sql}");
        }
    }

    #[test]
    fn destructive_statements_are_destructive() {
        for (sql, reason) in [
            ("UPDATE users SET active = false", "UPDATE без WHERE"),
            ("DELETE FROM users", "DELETE без WHERE"),
            ("DROP TABLE users", "DROP"),
            ("DROP DATABASE shop", "DROP"),
            ("TRUNCATE users", "TRUNCATE"),
            ("ALTER TABLE users DROP COLUMN email", "ALTER … DROP"),
        ] {
            let v = pg(sql);
            assert_eq!(v.class, SqlClass::Destructive, "{sql}: {v:?}");
            assert!(v.is_destructive());
            assert!(v.reasons[0].starts_with(reason), "{sql}: {:?}", v.reasons);
        }
        assert!(my("DELETE FROM users LIMIT 10").is_destructive());
        assert!(my("TRUNCATE TABLE users").is_destructive());
    }

    #[test]
    fn multi_statement_takes_the_most_dangerous_class() {
        let v = pg("SELECT 1; DELETE FROM users; INSERT INTO t VALUES (1)");
        assert_eq!(v.class, SqlClass::Destructive);
        assert_eq!(v.statements, 3);
        assert_eq!(v.reasons[0], "DELETE без WHERE");
        assert_eq!(pg("SELECT 1; SELECT 2").class, SqlClass::Read);
        assert_eq!(pg("SELECT 1; UPDATE t SET a = 1 WHERE id = 2").class, SqlClass::Write);
    }

    #[test]
    fn transactions_are_conservative() {
        // Transaction control is not known to be read-only.
        let v = pg("BEGIN; SELECT * FROM t; COMMIT");
        assert_eq!(v.class, SqlClass::Write);
        let v = pg("START TRANSACTION READ ONLY; SELECT 1; ROLLBACK");
        assert_eq!(v.class, SqlClass::Write);
    }

    #[test]
    fn writes_hidden_in_reads_are_writes() {
        let v = pg("WITH gone AS (DELETE FROM users RETURNING id) SELECT pg_catalog.count(*) FROM gone");
        assert_eq!(v.class, SqlClass::Destructive, "{v:?}");
        let v = pg("WITH n AS (INSERT INTO t VALUES (1) RETURNING id) SELECT * FROM n");
        assert_eq!(v.class, SqlClass::Write, "{v:?}");
        assert_eq!(pg("SELECT * INTO backup FROM users").class, SqlClass::Write);
        assert_eq!(pg("SELECT * FROM users FOR UPDATE").class, SqlClass::Write);
        assert_eq!(my("SELECT * FROM users INTO OUTFILE '/tmp/u'").class, SqlClass::Write);
    }

    #[test]
    fn explain_analyze_runs_the_statement() {
        assert_eq!(pg("EXPLAIN SELECT * FROM t").class, SqlClass::Read);
        assert_eq!(pg("EXPLAIN DELETE FROM t").class, SqlClass::Read);
        assert_eq!(pg("EXPLAIN ANALYZE SELECT * FROM t").class, SqlClass::Read);
        assert!(pg("EXPLAIN ANALYZE DELETE FROM t").is_destructive());
        assert!(pg("EXPLAIN (ANALYZE) DELETE FROM t").is_destructive());
        assert!(pg("EXPLAIN (ANALYZE true, BUFFERS) DELETE FROM t").is_destructive());
        assert_eq!(pg("EXPLAIN (ANALYZE false) DELETE FROM t").class, SqlClass::Read);
    }

    #[test]
    fn unknown_functions_make_a_write() {
        for sql in [
            "SELECT pg_terminate_backend(123)",
            "SELECT nextval('orders_id_seq')",
            "SELECT set_config('search_path', 'x', false)",
            "SELECT pg_catalog.pg_terminate_backend(123)",
            "SELECT my_report()",
            "SELECT public.count(*) FROM t",
            "SELECT * FROM dblink('host=x', 'DELETE FROM t') AS r(a int)",
        ] {
            let v = pg(sql);
            assert_eq!(v.class, SqlClass::Write, "{sql}: {v:?}");
            assert!(v.reasons.iter().any(|r| r.contains("функция")), "{sql}: {v:?}");
        }
        assert_eq!(my("SELECT SLEEP(100)").class, SqlClass::Write);
        assert_eq!(my("SELECT GET_LOCK('x', 10)").class, SqlClass::Write);
    }

    #[test]
    fn unparsable_and_empty_text_is_a_write() {
        for sql in ["", "   ", "-- only a comment", "\\copy t to 'x'", "SELEC * FROM t", "cat /etc/passwd"] {
            let v = pg(sql);
            assert_eq!(v.class, SqlClass::Write, "{sql:?}: {v:?}");
            assert_eq!(v.statements, 0);
        }
    }

    #[test]
    fn oversized_query_is_not_parsed() {
        let sql = format!("SELECT '{}'", "a".repeat(MAX_SQL_CHARS));
        let v = pg(&sql);
        assert_eq!(v.class, SqlClass::Write);
        assert_eq!(v.statements, 0);
    }

    #[test]
    fn decision_follows_the_class() {
        use CommandConfirmMode::*;
        let read = pg("SELECT 1");
        assert_eq!(read.decision(Never), ConfirmDecision::AutoApproved);
        assert_eq!(read.decision(Allowlist), ConfirmDecision::AutoApproved);
        assert_eq!(read.decision(Always), ConfirmDecision::NeedsConfirmation);
        assert_eq!(read.decision(Explain), ConfirmDecision::NeedsConfirmation);
        for sql in ["INSERT INTO t VALUES (1)", "DROP TABLE t"] {
            let v = pg(sql);
            for mode in [Never, Allowlist, Always, Explain] {
                assert_eq!(v.decision(mode), ConfirmDecision::NeedsConfirmation, "{sql} {mode:?}");
            }
        }
    }

    #[test]
    fn trace_names_class_reason_and_target() {
        let t = target();
        assert_eq!(
            pg("SELECT 1").trace(&t),
            "SQL-гейт: чтение — postgres database shop (app@db1 via bastion, tags: prod)"
        );
        let trace = pg("DELETE FROM users").trace(&t);
        assert!(trace.starts_with("SQL-гейт: деструктив (DELETE без WHERE) — необратимо"), "{trace}");
        assert!(trace.ends_with("tags: prod)"));
    }

    #[test]
    fn an_unclosed_transaction_is_detected() {
        for sql in ["BEGIN", "START TRANSACTION", "BEGIN; UPDATE t SET a = 1 WHERE id = 1"] {
            assert!(leaves_transaction_open(DbEngine::Postgres, sql), "{sql}");
        }
        for sql in [
            "SELECT 1",
            "BEGIN; UPDATE t SET a = 1 WHERE id = 1; COMMIT",
            "START TRANSACTION; DELETE FROM t WHERE id = 1; ROLLBACK",
            "COMMIT",
            "not sql at all",
        ] {
            assert!(!leaves_transaction_open(DbEngine::Postgres, sql), "{sql}");
        }
        assert!(leaves_transaction_open(DbEngine::Mysql, "START TRANSACTION"));
        // A savepoint rollback or a chained end keeps a transaction open.
        for sql in [
            "BEGIN; UPDATE t SET a = 1 WHERE id = 1; SAVEPOINT s; ROLLBACK TO s",
            "BEGIN; UPDATE t SET a = 1 WHERE id = 1; COMMIT AND CHAIN",
            "BEGIN; UPDATE t SET a = 1 WHERE id = 1; ROLLBACK AND CHAIN",
        ] {
            assert!(leaves_transaction_open(DbEngine::Postgres, sql), "{sql}");
        }
        assert!(!leaves_transaction_open(
            DbEngine::Postgres,
            "BEGIN; SAVEPOINT s; ROLLBACK TO s; COMMIT"
        ));
        // Text too long to check counts as open.
        let padded = format!("BEGIN; UPDATE t SET a = 1 WHERE id = 1;{}", " ".repeat(MAX_SQL_CHARS));
        assert!(leaves_transaction_open(DbEngine::Postgres, &padded));
    }

    #[test]
    fn sql_keyword_spells_variants() {
        assert_eq!(sql_keyword("DropFunction"), "DROP FUNCTION");
        assert_eq!(sql_keyword("Insert"), "INSERT");
    }
}
