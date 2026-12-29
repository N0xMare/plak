//! The `sessions_query` admission guard: a SQLite tokenizer that proves one
//! statement is a single read-only `SELECT` over the allowlisted relations,
//! then returns that statement as its own token stream, without comments,
//! so the engine parses exactly the tokens this guard checked.

use std::collections::BTreeSet;

/// Longest statement a caller may submit.
pub const MAX_QUERY_BYTES: usize = 8 * 1024;

/// The only relations a query may name, besides its own top-level CTEs.
pub const ALLOWED_RELATIONS: [&str; 4] = [
    "sessions_v",
    "history_turns_v",
    "usage_events_v",
    "home_history_fts",
];

/// Relation references (including subqueries and `VALUES`) one query may make.
const MAX_RELATIONS: usize = 6;

/// Values allowed in a single `IN (...)` list.
const MAX_IN_VALUES: usize = 32;

/// `OR` operators allowed in one statement, capping SQLite's `OR`-to-`IN`
/// rewrite fan-out on single-table index probes.
const MAX_OR_OPERATORS: usize = 32;

/// An admitted query and plan-guard flags: `IN` and `OR` equality chains turn
/// unique index lookups into multi-probe loops invisible to `EXPLAIN QUERY PLAN`,
/// and `has_outer_join` tells `bounded_plan` whether a `LEFT-JOIN` plan row
/// could be user-authored rather than `sessions_v`'s built-in
/// `home_session_override` lookup.
#[derive(Debug, Eq, PartialEq)]
pub struct Admitted {
    /// Comment-free token stream joined by single spaces.
    pub sql: String,
    /// Whether the statement contains any `IN` or `OR` operator.
    pub has_multi_probe: bool,
    /// Whether the statement contains `LEFT`, `RIGHT`, `FULL`, or `OUTER`.
    pub has_outer_join: bool,
}

/// Each compound arm may walk one relation. Sorting its output is safe
/// when every other loop looks up at most one row. When `allow_unique` is
/// false (the query contains `IN` or `OR`), every `SEARCH` counts as a walk
/// except `sessions_v`'s internal `home_session_override` primary-key
/// `LEFT-JOIN` (when the user query itself contains no outer join).
pub(super) fn bounded_plan(
    rows: &[Vec<serde_json::Value>],
    allow_unique: bool,
    allow_view_override: bool,
) -> bool {
    let mut compound = None;
    let mut walking = false;
    for row in rows {
        let Some(detail) = row.get(3).and_then(serde_json::Value::as_str) else {
            return false;
        };
        // A correlated compound subquery must not reset the outer loop's budget.
        if row[1] == 0 && (detail == "COMPOUND QUERY" || detail.starts_with("MERGE (")) {
            compound = Some(&row[0]);
        } else if compound == Some(&row[1]) {
            walking = false;
        } else if detail.starts_with("SCAN ")
            || (detail.starts_with("SEARCH ")
                && !(allow_unique && unique_lookup(detail))
                && !(allow_view_override
                    && detail == "SEARCH o USING PRIMARY KEY (tree=?) LEFT-JOIN"))
        {
            if walking {
                return false;
            }
            walking = true;
        }
    }
    !rows.is_empty()
}

// SQLite also uses the unique history index for non-unique prefix searches.
fn unique_lookup(detail: &str) -> bool {
    let detail = detail.strip_suffix(" LEFT-JOIN").unwrap_or(detail);
    matches!(
        detail.rsplit_once(" USING ").map(|(_, access)| access),
        Some(
            "PRIMARY KEY (tree=?)"
                | "PRIMARY KEY (id=?)"
                | "INTEGER PRIMARY KEY (rowid=?)"
                | "INDEX sqlite_autoindex_home_history_turn_1 (tree=? AND turn_id=? AND ord=?)"
                | "COVERING INDEX sqlite_autoindex_home_history_turn_1 (tree=? AND turn_id=? AND ord=?)"
        )
    )
}

/// Wildcard (`*`) projections allowed in one query, preventing column bombs.
const MAX_WILDCARDS: usize = 8;

/// Words refused anywhere outside string literals, as bare or quoted
/// identifiers: every write, schema, transaction, pragma verb, recursion,
/// and internal Home tables (defense in depth alongside relation allowlist).
const FORBIDDEN: [&str; 54] = [
    "insert",
    "update",
    "delete",
    "replace",
    "upsert",
    "drop",
    "create",
    "alter",
    "attach",
    "detach",
    "pragma",
    "vacuum",
    "reindex",
    "analyze",
    "begin",
    "commit",
    "rollback",
    "savepoint",
    "release",
    "trigger",
    "load_extension",
    "recursive",
    "explain",
    "returning",
    "conflict",
    // Non-allowlisted Home / protocol / internal tables (defense in depth).
    "home_identity",
    "home_settings",
    "home_runner_pin",
    "home_runner_roots",
    "home_directory",
    "home_new_session",
    "home_stop_session",
    "home_session_override",
    "home_usage_event",
    "home_blob",
    "home_wire_ticket",
    "home_wire_upload",
    "home_mcp_listing",
    "home_history_turn",
    "home_redelivery_failures",
    "home_import_stage",
    "home_import_chunk",
    "home_import_hold",
    "home_project",
    "home_session_folder",
    "cloud_admission",
    "fts5",
    "fts5vocab",
    "dbstat",
    "generate_series",
    "json_each",
    "json_tree",
    "jsonb_each",
    "jsonb_tree",
];

/// Identifier prefixes refused anywhere: SQLite's catalogs and internal
/// tables, pragma table functions, FTS5 shadow tables, and platform tables.
const FORBIDDEN_PREFIXES: [&str; 5] = [
    "sqlite_",
    "pragma_",
    "_cf_",
    "object_protocol_",
    "home_history_fts_",
];

/// Safe read-only SQLite scalar, aggregate, date, JSON, and FTS5 functions.
/// Any other `ident(...)` call (such as `hex`, `zeroblob`, `randomblob`,
/// `printf`, `format`, `group_concat`, `char`, `unicode`, `load_extension`)
/// is refused by allowlist.
const ALLOWED_FUNCTIONS: [&str; 38] = [
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "total",
    "length",
    "octet_length",
    "lower",
    "upper",
    "substr",
    "substring",
    "trim",
    "ltrim",
    "rtrim",
    "instr",
    "coalesce",
    "ifnull",
    "nullif",
    "iif",
    "abs",
    "round",
    "typeof",
    "datetime",
    "date",
    "time",
    "strftime",
    "unixepoch",
    "julianday",
    "json_extract",
    "json_type",
    "json_array_length",
    "snippet",
    "bm25",
    "highlight",
    "rank",
    "row_number",
    "dense_rank",
];

/// SQL keywords that may legitimately precede `(` without being a function call.
const CALL_KEYWORDS: [&str; 35] = [
    "select",
    "from",
    "where",
    "and",
    "or",
    "not",
    "in",
    "exists",
    "cast",
    "case",
    "when",
    "then",
    "else",
    "as",
    "join",
    "on",
    "using",
    "having",
    "over",
    "filter",
    "distinct",
    "between",
    "by",
    "is",
    "like",
    "match",
    "glob",
    "limit",
    "offset",
    "union",
    "except",
    "intersect",
    "values",
    "all",
    "partition",
];

/// Words that end a `FROM` clause at their nesting level.
/// Note: `window` is intentionally excluded because SQLite accepts `window` as
/// an unquoted table alias (`FROM sessions_v window, other_table`).
const CLAUSE_END: [&str; 10] = [
    "where",
    "group",
    "having",
    "order",
    "limit",
    "union",
    "except",
    "intersect",
    "select",
    "values",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    /// A bare identifier or keyword.
    Word,
    /// A quoted identifier: `"…"`, `` `…` `` or `[…]`.
    Quoted,
    /// A string literal.
    Text,
    /// A blob literal.
    Blob,
    /// A numeric literal.
    Number,
    /// An operator or punctuation.
    Punct,
}

#[derive(Clone, Debug)]
struct Token<'a> {
    kind: Kind,
    raw: &'a str,
    /// The case-folded identifier name of a word or quoted identifier.
    name: String,
}

impl Token<'_> {
    fn is(&self, punct: &str) -> bool {
        self.kind == Kind::Punct && self.raw == punct
    }

    fn word(&self, word: &str) -> bool {
        self.kind == Kind::Word && self.name == word
    }

    fn identifier(&self) -> bool {
        matches!(self.kind, Kind::Word | Kind::Quoted)
    }
}

fn identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

/// SQLite's whitespace: tab, newline, vertical tab, form feed, carriage
/// return and space.
const fn space(byte: u8) -> bool {
    matches!(byte, 0x09..=0x0d | 0x20)
}

/// The end of a quoted run opened at `start`, where a doubled `close` is an
/// escape unless `close` is `]`.
fn quoted(bytes: &[u8], start: usize, close: u8) -> Result<usize, &'static str> {
    let mut at = start + 1;
    loop {
        match bytes.get(at) {
            None => return Err("unterminated quoted text"),
            Some(&byte) if byte == close => {
                if close != b']' && bytes.get(at + 1) == Some(&close) {
                    at += 2;
                } else {
                    return Ok(at + 1);
                }
            }
            Some(_) => at += 1,
        }
    }
}

fn tokenize(sql: &str) -> Result<Vec<Token<'_>>, &'static str> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let start = at;
        let next = bytes.get(at + 1).copied();
        let kind = match byte {
            _ if space(byte) => {
                at += 1;
                continue;
            }
            b'-' if next == Some(b'-') => {
                at = bytes[at..]
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .map_or(bytes.len(), |end| at + end + 1);
                continue;
            }
            b'/' if next == Some(b'*') => {
                let end = sql[at + 2..]
                    .find("*/")
                    .ok_or("unterminated block comment")?;
                at += 2 + end + 2;
                continue;
            }
            b'\'' => {
                at = quoted(bytes, at, b'\'')?;
                Kind::Text
            }
            b'"' | b'`' => {
                at = quoted(bytes, at, byte)?;
                Kind::Quoted
            }
            b'[' => {
                at = quoted(bytes, at, b']')?;
                Kind::Quoted
            }
            b'x' | b'X' if next == Some(b'\'') => {
                at = quoted(bytes, at + 1, b'\'')?;
                Kind::Blob
            }
            _ if byte.is_ascii_digit()
                || (byte == b'.' && next.is_some_and(|b| b.is_ascii_digit())) =>
            {
                at = number(bytes, at);
                if bytes.get(at).copied().is_some_and(identifier_byte) {
                    return Err("malformed number");
                }
                Kind::Number
            }
            _ if byte.is_ascii_alphabetic() || byte == b'_' => {
                while bytes.get(at).copied().is_some_and(identifier_byte) {
                    at += 1;
                }
                Kind::Word
            }
            _ if byte >= 0x80 => {
                return Err("non-ASCII bytes are allowed only inside string literals");
            }
            b'?' | b':' | b'@' | b'$' | b'#' => return Err("parameters are not supported"),
            _ => {
                let rest = &sql[at..];
                let operator = ["->>", "<=", ">=", "<>", "!=", "==", "||", "<<", ">>", "->"]
                    .into_iter()
                    .find(|operator| rest.starts_with(operator))
                    .or_else(|| {
                        [
                            "(", ")", ",", ";", "+", "-", "*", "/", "%", "<", ">", "=", "&", "|",
                            "~", ".",
                        ]
                        .into_iter()
                        .find(|operator| rest.starts_with(operator))
                    })
                    .ok_or("unsupported character")?;
                at += operator.len();
                Kind::Punct
            }
        };
        let raw = &sql[start..at];
        let name = match kind {
            Kind::Word => raw.to_ascii_lowercase(),
            Kind::Quoted => {
                let close = if raw.starts_with('[') { "]" } else { &raw[..1] };
                raw[1..raw.len() - 1]
                    .replace(&format!("{close}{close}"), close)
                    .to_ascii_lowercase()
            }
            _ => String::new(),
        };
        tokens.push(Token { kind, raw, name });
    }
    Ok(tokens)
}

fn number(bytes: &[u8], mut at: usize) -> usize {
    let digits = |at: &mut usize, hex: bool| {
        while bytes
            .get(*at)
            .is_some_and(|&b| b == b'_' || b.is_ascii_digit() || (hex && b.is_ascii_hexdigit()))
        {
            *at += 1;
        }
    };
    if bytes[at] == b'0' && matches!(bytes.get(at + 1), Some(b'x' | b'X')) {
        at += 2;
        digits(&mut at, true);
        return at;
    }
    digits(&mut at, false);
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        digits(&mut at, false);
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(at + 1), Some(b'+' | b'-')));
        if bytes.get(at + 1 + sign).is_some_and(u8::is_ascii_digit) {
            at += 1 + sign;
            digits(&mut at, false);
        }
    }
    at
}

/// One parenthesized level of the statement.
#[derive(Default)]
struct Frame {
    /// Inside a `FROM` clause at this level: a comma names another relation.
    from: bool,
    /// The top-level CTE whose body this level is.
    cte: Option<String>,
}

/// Where the top-level `WITH` list is.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Ctes {
    Name,
    AfterName,
    AfterAs,
    InBody,
    AfterBody,
    Done,
}

/// Checks `sql` and returns the admitted statement to run: its tokens joined by
/// single spaces, without comments or a trailing semicolon, plus whether it
/// contains an `IN` operator.
///
/// # Errors
/// Returns why the statement is refused.
pub fn admit(sql: &str) -> Result<Admitted, String> {
    if sql.trim().is_empty() {
        return Err("the query is empty".into());
    }
    if sql.len() > MAX_QUERY_BYTES {
        return Err(format!("the query exceeds {MAX_QUERY_BYTES} bytes"));
    }
    let mut tokens = tokenize(sql)?;
    if tokens.last().is_some_and(|token| token.is(";")) {
        tokens.pop();
    }
    if tokens.iter().any(|token| token.is(";")) {
        return Err("only one statement is allowed".into());
    }
    let first = tokens.first().ok_or("the query is empty")?;
    if !(first.word("select") || first.word("with")) {
        return Err("the query must start with SELECT or WITH".into());
    }
    if tokens.iter().filter(|token| token.is("*")).count() > MAX_WILDCARDS {
        return Err(format!("at most {MAX_WILDCARDS} `*` wildcards are allowed"));
    }
    for token in &tokens {
        if token.kind == Kind::Quoted && !token.raw.is_ascii() {
            return Err("non-ASCII identifiers are not allowed".into());
        }
        if token.identifier()
            && (FORBIDDEN.contains(&token.name.as_str())
                || FORBIDDEN_PREFIXES
                    .iter()
                    .any(|prefix| token.name.starts_with(prefix)))
        {
            return Err(format!("`{}` is not allowed", token.raw));
        }
    }
    if tokens.iter().skip(1).any(|token| token.word("with")) {
        return Err("WITH is allowed only at the start of the query".into());
    }
    let (cte_names, has_multi_probe) = relations(&tokens)?;
    // Enforce a strict function allowlist on every `ident(...)` that is not
    // an actual CTE header (`WITH name(col, ...) AS (...)`) or SQL keyword.
    for (idx, token) in tokens.iter().enumerate() {
        if token.identifier()
            && tokens.get(idx + 1).is_some_and(|next| next.is("("))
            && !cte_names.contains(&idx)
            && !(token.kind == Kind::Word && CALL_KEYWORDS.contains(&token.name.as_str()))
            && !ALLOWED_FUNCTIONS.contains(&token.name.as_str())
        {
            return Err(format!("function `{}` is not allowed", token.raw));
        }
    }
    let has_outer_join = tokens.iter().any(|token| {
        token.kind == Kind::Word
            && matches!(token.name.as_str(), "left" | "right" | "full" | "outer")
    });
    Ok(Admitted {
        sql: tokens
            .iter()
            .map(|token| token.raw)
            .collect::<Vec<_>>()
            .join(" "),
        has_multi_probe,
        has_outer_join,
    })
}

/// Proves every relation the statement reads is allowlisted or a top-level
/// CTE defined before the reference. CTEs are visible to the whole
/// statement, so a CTE name never falls through to a stored table; a CTE
/// that names itself or a later CTE (recursion) is refused. Returns the
/// token indices of CTE header names so the function allowlist ignores
/// `WITH cte(col, ...) AS (...)`, and whether the query contains `IN` or `OR`.
fn relations(tokens: &[Token<'_>]) -> Result<(BTreeSet<usize>, bool), &'static str> {
    let mut frames = vec![Frame::default()];
    let mut ctes = if tokens[0].word("with") {
        Ctes::Name
    } else {
        Ctes::Done
    };
    let mut pending = String::new();
    let mut defined = BTreeSet::new();
    let mut cte_name_indices = BTreeSet::new();
    let mut has_multi_probe = false;
    let mut or_count = 0_usize;
    let mut expect = false;
    let mut named = 0;
    let mut at = usize::from(ctes == Ctes::Name);
    while let Some(token) = tokens.get(at) {
        let token_idx = at;
        at += 1;
        if frames.len() == 1 && ctes != Ctes::Done && ctes != Ctes::InBody {
            match ctes {
                Ctes::Name if token.identifier() => {
                    if ALLOWED_RELATIONS.contains(&token.name.as_str())
                        || defined.contains(&token.name)
                    {
                        return Err("CTE name cannot shadow an allowlisted or prior relation");
                    }
                    cte_name_indices.insert(token_idx);
                    pending.clone_from(&token.name);
                    ctes = Ctes::AfterName;
                }
                Ctes::AfterName if token.is("(") => {
                    // The CTE's column names.
                    loop {
                        let column = tokens.get(at).ok_or("unbalanced parentheses")?;
                        let separator = tokens.get(at + 1).ok_or("unbalanced parentheses")?;
                        if !column.identifier() || !(separator.is(",") || separator.is(")")) {
                            return Err("malformed CTE column list");
                        }
                        at += 2;
                        if separator.is(")") {
                            break;
                        }
                    }
                }
                Ctes::AfterName if token.word("as") => ctes = Ctes::AfterAs,
                Ctes::AfterAs if token.word("not") || token.word("materialized") => {}
                Ctes::AfterAs if token.is("(") => {
                    frames.push(Frame {
                        from: false,
                        cte: Some(std::mem::take(&mut pending)),
                    });
                    ctes = Ctes::InBody;
                }
                Ctes::AfterBody if token.is(",") => ctes = Ctes::Name,
                Ctes::AfterBody if token.word("select") => ctes = Ctes::Done,
                _ => return Err("malformed WITH clause"),
            }
            continue;
        }
        if expect {
            expect = false;
            if token.is("(") {
                // Count subqueries / parenthesized joins against MAX_RELATIONS
                // so cross-joined `(VALUES ...)` cannot bypass the join bound.
                named += 1;
                if named > MAX_RELATIONS {
                    return Err("a query may read at most 6 relations");
                }
                if tokens.get(at).is_some_and(|next| next.word("values")) {
                    return Err("VALUES subqueries are not allowed in FROM");
                }
                let nested = tokens.get(at).is_some_and(|next| next.word("select"));
                frames.push(Frame {
                    from: !nested,
                    cte: None,
                });
                expect = !nested;
                continue;
            }
            relation(tokens, at - 1, &defined, &mut named)?;
            continue;
        }
        let top = frames.last_mut().ok_or("unbalanced parentheses")?;
        if token.is("(") {
            frames.push(Frame::default());
        } else if token.is(")") {
            let closed = frames.pop().ok_or("unbalanced parentheses")?;
            if frames.is_empty() {
                return Err("unbalanced parentheses");
            }
            if let Some(name) = closed.cte {
                defined.insert(name);
                ctes = Ctes::AfterBody;
            }
        } else if token.word("from")
            && !tokens
                .get(at.saturating_sub(2))
                .is_some_and(|prev| prev.word("distinct"))
        {
            top.from = true;
            expect = true;
        } else if token.word("join") {
            top.from = true;
            expect = true;
        } else if token.is(",") && top.from {
            expect = true;
        } else if token.word("in") {
            has_multi_probe = true;
            // `x IN name` reads a table; SQLite also takes a string there.
            if tokens.get(at).is_some_and(|next| next.is("(")) {
                check_in_list(tokens, at)?;
            } else if tokens.get(at).is_some() {
                relation(tokens, at, &defined, &mut named)?;
                at += 1;
            }
        } else if token.word("or") {
            has_multi_probe = true;
            or_count += 1;
            if or_count > MAX_OR_OPERATORS {
                return Err("at most 32 OR operators are allowed");
            }
        } else if token.kind == Kind::Word && CLAUSE_END.contains(&token.name.as_str()) {
            // `ON` is not here: a comma join may follow a join constraint.
            top.from = false;
        }
    }
    if expect {
        return Err("a relation is missing");
    }
    if frames.len() != 1 || ctes != Ctes::Done {
        return Err("unbalanced parentheses");
    }
    Ok((cte_name_indices, has_multi_probe))
}

/// Caps `IN (...)` value lists (including `IN (VALUES ...)`), leaving
/// `IN (SELECT ...)` subqueries to the relation and query-plan guards.
fn check_in_list(tokens: &[Token<'_>], open: usize) -> Result<(), &'static str> {
    if tokens.get(open + 1).is_some_and(|next| next.word("select")) {
        return Ok(());
    }
    if tokens.get(open + 1).is_some_and(|next| next.is(")")) {
        return Ok(());
    }
    let mut depth = 0_usize;
    let mut items = 1_usize;
    let mut pos = open + 1;
    while let Some(token) = tokens.get(pos) {
        if token.is("(") {
            depth += 1;
        } else if token.is(")") {
            if depth == 0 {
                return Ok(());
            }
            depth -= 1;
        } else if token.is(",") && depth == 0 {
            items += 1;
            if items > MAX_IN_VALUES {
                return Err("at most 32 values are allowed in an IN list");
            }
        }
        pos += 1;
    }
    Err("unbalanced parentheses")
}

/// Checks the relation named at `at`.
fn relation(
    tokens: &[Token<'_>],
    at: usize,
    defined: &BTreeSet<String>,
    named: &mut usize,
) -> Result<(), &'static str> {
    *named += 1;
    if *named > MAX_RELATIONS {
        return Err("a query may read at most 6 relations");
    }
    let token = &tokens[at];
    if !token.identifier() {
        return Err("a relation must be named");
    }
    match tokens.get(at + 1) {
        Some(next) if next.is(".") => return Err("schema-qualified relations are not allowed"),
        Some(next) if next.is("(") => return Err("table-valued functions are not allowed"),
        _ => {}
    }
    if ALLOWED_RELATIONS.contains(&token.name.as_str()) || defined.contains(&token.name) {
        Ok(())
    } else {
        Err(
            "only sessions_v, history_turns_v, usage_events_v, home_history_fts and the query's own CTEs may be read",
        )
    }
}
