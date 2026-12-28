//! Recursive-descent parser for the EliteSQL SQL V1 subset. Everything outside
//! the subset is rejected at parse time with an explicit message, per the
//! design principle: "hacer facil lo comun y explicito lo avanzado".

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock, RwLock};

use crate::error::{Error, Result};
use crate::value::ColumnType;

use super::ast::*;
use super::lexer::{lex, Lexed, Tok};

const MAX_EXPR_DEPTH: u32 = 64;
/// Predicate terms per statement (operands of AND/OR chains). Chains are
/// n-ary, so their length no longer costs stack; this bounds the time and
/// memory one statement can spend on its predicate.
pub(crate) const MAX_EXPR_TERMS: usize = 100_000;
const PARSE_CACHE_ENTRIES: usize = 256;
const PARSE_CACHE_BYTES: usize = 1024 * 1024;
const MAX_CACHED_SQL_BYTES: usize = 64 * 1024;
type ParsedColumnType = (
    ColumnType,
    Option<usize>,
    Option<usize>,
    Option<Vec<String>>,
);

/// Reserved words that can never be a table alias.
const RESERVED: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "OUTER",
    "CROSS",
    "ON",
    "AND",
    "OR",
    "NOT",
    "ORDER",
    "BY",
    "LIMIT",
    "OFFSET",
    "GROUP",
    "HAVING",
    "UNION",
    "AS",
    "IN",
    "IS",
    "NULL",
    "VALUES",
    "INSERT",
    "INTO",
    "UPDATE",
    "SET",
    "DELETE",
    "CREATE",
    "TABLE",
    "INDEX",
    "UNIQUE",
    "TRUE",
    "FALSE",
    "ASC",
    "DESC",
    "EXCEPT",
    "INTERSECT",
    "DROP",
    "ALTER",
    "ADD",
    "RENAME",
    "COLUMN",
    "DEFAULT",
    // Not part of the dialect, but reserved so `FROM t FOR UPDATE` reports the
    // locking clause instead of silently aliasing the table `for`.
    "FOR",
    "LOCK",
];

fn is_select_kw(lexed: &Lexed) -> bool {
    matches!(&lexed.tok, Tok::Ident(w) if w.eq_ignore_ascii_case("SELECT"))
}

pub(crate) fn parse(sql: &str) -> Result<Statement> {
    let toks = lex(sql)?;
    let mut p = Parser {
        toks,
        pos: 0,
        expr_terms: 0,
    };
    let stmt = p.parse_statement()?;
    // Optional trailing semicolon, then end of input.
    p.eat(&Tok::Semi);
    if let Some(t) = p.peek() {
        if t.tok == Tok::Semi || matches!(&t.tok, Tok::Ident(_)) {
            return Err(p.err_at("only one statement per call is supported"));
        }
        return Err(p.err_at("unexpected trailing input"));
    }
    Ok(stmt)
}

struct ParseCache {
    /// Shared so a hit copies a pointer under the lock and the tree after it.
    statements: HashMap<String, Arc<Statement>>,
    insertion_order: VecDeque<String>,
    sql_bytes: usize,
}

impl ParseCache {
    fn new() -> Self {
        Self {
            statements: HashMap::new(),
            insertion_order: VecDeque::new(),
            sql_bytes: 0,
        }
    }

    fn insert(&mut self, sql: &str, statement: Statement) {
        if sql.len() > MAX_CACHED_SQL_BYTES || self.statements.contains_key(sql) {
            return;
        }
        while self.statements.len() >= PARSE_CACHE_ENTRIES
            || self.sql_bytes.saturating_add(sql.len()) > PARSE_CACHE_BYTES
        {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            if self.statements.remove(&oldest).is_some() {
                self.sql_bytes = self.sql_bytes.saturating_sub(oldest.len());
            }
        }
        if self.sql_bytes.saturating_add(sql.len()) <= PARSE_CACHE_BYTES {
            self.sql_bytes = self.sql_bytes.saturating_add(sql.len());
            self.insertion_order.push_back(sql.to_owned());
            self.statements.insert(sql.to_owned(), Arc::new(statement));
        }
    }
}

static PARSE_CACHE: OnceLock<RwLock<ParseCache>> = OnceLock::new();

/// Parse SQL through a bounded process-wide AST cache. Binding always mutates
/// a clone, so parameter values and statement timestamps can never leak across
/// executions or database handles.
///
/// Every statement of every connection comes through here, so a hit shares
/// the lock with other hits and copies only a pointer under it; the tree is
/// cloned after it is released. Cloning the tree under a mutex was the
/// largest queue in the server once the state lock stopped being one.
pub(crate) fn parse_cached(sql: &str) -> Result<Statement> {
    let cache = PARSE_CACHE.get_or_init(|| RwLock::new(ParseCache::new()));
    let hit = cache
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .statements
        .get(sql)
        .cloned();
    if let Some(statement) = hit {
        #[cfg(test)]
        PARSE_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return Ok((*statement).clone());
    }
    let statement = parse(sql)?;
    cache
        .write()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(sql, statement.clone());
    Ok(statement)
}

#[cfg(test)]
static PARSE_CACHE_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

struct Parser {
    toks: Vec<Lexed>,
    pos: usize,
    /// Operands of AND/OR chains seen so far in this statement.
    expr_terms: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Lexed> {
        self.toks.get(self.pos)
    }

    fn peek2(&self) -> Option<&Lexed> {
        self.toks.get(self.pos + 1)
    }

    fn next(&mut self) -> Option<Lexed> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn err_at(&self, msg: &str) -> Error {
        match self.peek() {
            Some(t) => Error::Sql(format!("{msg} (at byte {})", t.pos)),
            None => Error::Sql(format!("{msg} (at end of input)")),
        }
    }

    fn is(&self, tok: &Tok) -> bool {
        self.peek().map(|t| &t.tok) == Some(tok)
    }

    fn eat(&mut self, tok: &Tok) -> bool {
        if self.is(tok) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, tok: &Tok, what: &str) -> Result<()> {
        if self.eat(tok) {
            Ok(())
        } else {
            Err(self.err_at(&format!("expected {what}")))
        }
    }

    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Lexed { tok: Tok::Ident(w), .. }) if w.eq_ignore_ascii_case(kw))
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.err_at(&format!("expected {kw}")))
        }
    }

    fn ident(&mut self, what: &str) -> Result<String> {
        match self.next() {
            Some(Lexed {
                tok: Tok::Ident(w), ..
            }) => Ok(w),
            _ => {
                self.pos = self.pos.saturating_sub(1);
                Err(self.err_at(&format!("expected {what}")))
            }
        }
    }

    // --- statements ----------------------------------------------------------

    fn parse_statement(&mut self) -> Result<Statement> {
        if self.eat_kw("SELECT") {
            return self.parse_select();
        }
        if self.eat_kw("INSERT") {
            return self.parse_insert();
        }
        if self.eat_kw("UPDATE") {
            return self.parse_update();
        }
        if self.eat_kw("DELETE") {
            return self.parse_delete();
        }
        if self.eat_kw("CREATE") {
            return self.parse_create();
        }
        if self.eat_kw("DROP") {
            return self.parse_drop();
        }
        if self.eat_kw("ALTER") {
            return self.parse_alter();
        }
        if self.eat_kw("EXPLAIN") {
            // ANALYZE would have to run the query and count rows; the plan is
            // static and estimate-free, so there is nothing to contrast yet.
            if self.is_kw("ANALYZE") {
                return Err(self.err_at("EXPLAIN ANALYZE is not supported; use EXPLAIN"));
            }
            if !self.eat_kw("SELECT") {
                return Err(self.err_at("EXPLAIN is only supported for SELECT"));
            }
            let Statement::Select(select) = self.parse_select()? else {
                unreachable!("parse_select returns Statement::Select");
            };
            return Ok(Statement::Explain(select));
        }
        for (kw, msg) in [
            ("WITH", "CTEs (WITH) are not supported in V1"),
            (
                "REPLACE",
                "REPLACE INTO is not supported; SELECT first, then INSERT or UPDATE inside a transaction",
            ),
            (
                "TRUNCATE",
                "TRUNCATE is not supported; use DELETE FROM table, or DROP TABLE and recreate it",
            ),
            (
                "BEGIN",
                "SQL transactions are not supported in V1; use the Txn API",
            ),
            (
                "COMMIT",
                "SQL transactions are not supported in V1; use the Txn API",
            ),
            (
                "ROLLBACK",
                "SQL transactions are not supported in V1; use the Txn API",
            ),
            ("PRAGMA", "PRAGMA is not supported"),
        ] {
            if self.is_kw(kw) {
                return Err(self.err_at(msg));
            }
        }
        Err(self.err_at("expected SELECT, INSERT, UPDATE, DELETE, CREATE, DROP or ALTER"))
    }

    // --- DROP ----------------------------------------------------------------

    fn parse_drop(&mut self) -> Result<Statement> {
        if self.eat_kw("TABLE") {
            let if_exists = self.parse_if_exists()?;
            let name = self.ident("table name")?;
            if self.eat_kw("CASCADE") || self.eat_kw("RESTRICT") {
                return Err(self.err_at(
                    "CASCADE/RESTRICT are not supported; there are no foreign keys in V1",
                ));
            }
            return Ok(Statement::DropTable { name, if_exists });
        }
        if self.eat_kw("INDEX") {
            let if_exists = self.parse_if_exists()?;
            // Index names are not stored (CREATE INDEX accepts and derives
            // them), so an index is identified the same way it is created.
            if !self.eat_kw("ON") {
                let _name = self.ident("index name or ON")?;
                if !self.eat_kw("ON") {
                    return Err(self.err_at(
                        "indexes are identified by their column: DROP INDEX ON table (column)",
                    ));
                }
            }
            let table = self.ident("table name")?;
            self.expect(&Tok::LParen, "'(' — DROP INDEX ON table (column)")?;
            let mut columns = vec![self.ident("column name")?];
            while self.eat(&Tok::Comma) {
                columns.push(self.ident("column name")?);
            }
            self.expect(&Tok::RParen, "')'")?;
            return Ok(Statement::DropIndex {
                table,
                columns,
                if_exists,
            });
        }
        for (kw, msg) in [
            (
                "DATABASE",
                "there is no DROP DATABASE: delete the database directory",
            ),
            ("SCHEMA", "there are no schemas in V1"),
            ("VIEW", "views are not supported in V1"),
            ("TRIGGER", "triggers are not supported in V1"),
        ] {
            if self.is_kw(kw) {
                return Err(self.err_at(msg));
            }
        }
        Err(self.err_at("expected TABLE or INDEX after DROP"))
    }

    fn parse_if_exists(&mut self) -> Result<bool> {
        if self.eat_kw("IF") {
            self.expect_kw("EXISTS")?;
            return Ok(true);
        }
        Ok(false)
    }

    // --- ALTER ---------------------------------------------------------------

    fn parse_alter(&mut self) -> Result<Statement> {
        if self.is_kw("INDEX") || self.is_kw("VIEW") || self.is_kw("DATABASE") {
            return Err(self.err_at("only ALTER TABLE is supported"));
        }
        self.expect_kw("TABLE")?;
        let table = self.ident("table name")?;

        if self.eat_kw("RENAME") {
            if self.eat_kw("TO") {
                let to = self.ident("new table name")?;
                return Ok(Statement::RenameTable { table, to });
            }
            self.eat_kw("COLUMN"); // optional
            let column = self.ident("column name")?;
            self.expect_kw("TO")?;
            let to = self.ident("new column name")?;
            return Ok(Statement::RenameColumn { table, column, to });
        }

        if self.eat_kw("ADD") {
            if self.is_kw("CONSTRAINT") || self.is_kw("PRIMARY") || self.is_kw("FOREIGN") {
                return Err(self.err_at("table constraints are not supported in V1"));
            }
            self.eat_kw("COLUMN"); // optional
            let column = self.parse_column_def()?;
            return Ok(Statement::AddColumn { table, column });
        }

        if self.eat_kw("DROP") {
            if self.is_kw("CONSTRAINT") {
                return Err(self.err_at("table constraints are not supported in V1"));
            }
            self.eat_kw("COLUMN"); // optional
            let if_exists = self.parse_if_exists()?;
            let column = self.ident("column name")?;
            return Ok(Statement::DropColumn {
                table,
                column,
                if_exists,
            });
        }

        if self.is_kw("ALTER") || self.is_kw("MODIFY") {
            return Err(self.err_at(
                "changing a column's type or nullability is not supported: add the new column, \
                 copy the values with UPDATE, then drop the old one",
            ));
        }
        Err(self.err_at("expected ADD, DROP or RENAME after ALTER TABLE <name>"))
    }

    fn parse_create(&mut self) -> Result<Statement> {
        if self.eat_kw("TABLE") {
            return self.parse_create_table();
        }
        let unique = self.eat_kw("UNIQUE");
        if self.eat_kw("INDEX") {
            return self.parse_create_index(unique);
        }
        if self.is_kw("VIEW") || self.is_kw("MATERIALIZED") {
            return Err(self.err_at("views are not supported in V1"));
        }
        if self.is_kw("TRIGGER") {
            return Err(self.err_at("triggers are not supported in V1"));
        }
        Err(self.err_at("expected TABLE or [UNIQUE] INDEX after CREATE"))
    }

    fn parse_create_table(&mut self) -> Result<Statement> {
        let name = self.ident("table name")?;
        self.expect(&Tok::LParen, "'('")?;
        let mut columns = Vec::new();
        loop {
            if self.is_kw("PRIMARY") || self.is_kw("CONSTRAINT") || self.is_kw("FOREIGN") {
                return Err(self.err_at(
                    "table constraints are not supported in V1; the primary key is the implicit 'id' (text ULID)",
                ));
            }
            columns.push(self.parse_column_def()?);
            if self.eat(&Tok::Comma) {
                continue;
            }
            self.expect(&Tok::RParen, "')' or ','")?;
            break;
        }
        Ok(Statement::CreateTable { name, columns })
    }

    /// `name type [NOT NULL] [DEFAULT literal]`, in any order of the two
    /// trailing clauses. Shared by CREATE TABLE and ALTER TABLE ADD COLUMN.
    fn parse_column_def(&mut self) -> Result<ColumnDef> {
        let name = self.ident("column name")?;
        let (ty, dim, max_length, enum_values) = self.parse_type()?;
        let mut not_null = false;
        let mut default = None;
        let mut identity = false;
        let mut foreign_key = None;
        let mut primary_key = false;
        loop {
            if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                not_null = true;
            } else if self.eat_kw("DEFAULT") {
                if default.is_some() {
                    return Err(self.err_at("duplicate DEFAULT clause"));
                }
                default = Some(self.parse_literal()?);
            } else if self.eat_kw("AUTO_INCREMENT") {
                if identity {
                    return Err(self.err_at("duplicate identity clause"));
                }
                identity = true;
                not_null = true;
            } else if self.eat_kw("GENERATED") {
                if identity {
                    return Err(self.err_at("duplicate identity clause"));
                }
                self.expect_kw("BY")?;
                self.expect_kw("DEFAULT")?;
                self.expect_kw("AS")?;
                self.expect_kw("IDENTITY")?;
                identity = true;
                not_null = true;
            } else if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                if primary_key {
                    return Err(self.err_at("duplicate PRIMARY KEY clause"));
                }
                primary_key = true;
                not_null = true;
            } else if self.eat_kw("REFERENCES") {
                if foreign_key.is_some() {
                    return Err(self.err_at("duplicate REFERENCES clause"));
                }
                let referenced_table = self.ident("referenced table")?;
                self.expect(&Tok::LParen, "'(' after referenced table")?;
                let referenced_column = self.ident("referenced column")?;
                self.expect(&Tok::RParen, "')' after referenced column")?;
                let mut on_delete = crate::schema::ReferentialAction::Restrict;
                if self.eat_kw("ON") {
                    self.expect_kw("DELETE")?;
                    if self.eat_kw("CASCADE") {
                        on_delete = crate::schema::ReferentialAction::Cascade;
                    } else if self.eat_kw("RESTRICT") {
                        on_delete = crate::schema::ReferentialAction::Restrict;
                    } else {
                        return Err(self.err_at("expected CASCADE or RESTRICT after ON DELETE"));
                    }
                }
                foreign_key = Some(crate::schema::ForeignKeyDef {
                    column: name.clone(),
                    referenced_table,
                    referenced_column,
                    on_delete,
                });
            } else if self.is_kw("UNIQUE") {
                return Err(self.err_at("inline UNIQUE is not supported; use CREATE UNIQUE INDEX"));
            } else if self.is_kw("CHECK") || self.is_kw("COLLATE") {
                return Err(self.err_at("column constraints are not supported in V1"));
            } else {
                break;
            }
        }
        if identity && ty != ColumnType::Int64 {
            return Err(self.err_at("AUTO_INCREMENT/IDENTITY requires an int column"));
        }
        if identity && default.is_some() {
            return Err(self.err_at("an identity column cannot also have DEFAULT"));
        }
        if primary_key && !identity && !(name == crate::schema::ID_COLUMN && ty == ColumnType::Text)
        {
            return Err(self.err_at(
                "an inline PRIMARY KEY is only supported on an AUTO_INCREMENT/IDENTITY column; EliteSQL retains its implicit text id as the physical key",
            ));
        }
        if name == crate::schema::ID_COLUMN
            && ty == ColumnType::Text
            && primary_key
            && (default.is_some() || foreign_key.is_some())
        {
            return Err(self.err_at(
                "the redundant id text PRIMARY KEY declaration cannot have DEFAULT or REFERENCES",
            ));
        }
        Ok(ColumnDef {
            name,
            ty,
            not_null,
            dim,
            max_length,
            enum_values,
            default,
            identity,
            primary_key,
            foreign_key,
        })
    }

    fn parse_type(&mut self) -> Result<ParsedColumnType> {
        let word = self.ident("column type")?;
        let ty = match word.to_ascii_lowercase().as_str() {
            "bool" => ColumnType::Bool,
            "int" | "integer" | "bigint" | "int64" => ColumnType::Int64,
            "float64" => ColumnType::Float64,
            "text" => ColumnType::Text,
            "longtext" => ColumnType::Text,
            "varchar" => {
                let max_length = if self.eat(&Tok::LParen) {
                    let length = self.parse_uint("varchar length")? as usize;
                    self.expect(&Tok::RParen, "')'")?;
                    if length == 0 {
                        return Err(Error::Sql("varchar length must be >= 1".into()));
                    }
                    Some(length)
                } else {
                    None
                };
                return Ok((ColumnType::Text, None, max_length, None));
            }
            "enum" => {
                self.expect(&Tok::LParen, "'(' after enum")?;
                let mut values = Vec::new();
                loop {
                    match self.parse_literal()? {
                        Literal::Str(value) => values.push(value),
                        _ => return Err(self.err_at("enum values must be string literals")),
                    }
                    if !self.eat(&Tok::Comma) {
                        break;
                    }
                }
                self.expect(&Tok::RParen, "')' after enum values")?;
                return Ok((ColumnType::Text, None, None, Some(values)));
            }
            "blob" => ColumnType::Blob,
            "timestamp" => ColumnType::Timestamp,
            "json" => ColumnType::Json,
            "date" => ColumnType::Date,
            "time" => ColumnType::Time,
            "vector" => {
                self.expect(&Tok::LParen, "'(' — vector needs a dimension: vector(N)")?;
                let dim = self.parse_uint("vector dimension")? as usize;
                self.expect(&Tok::RParen, "')'")?;
                if dim == 0 {
                    return Err(Error::Sql("vector dimension must be >= 1".into()));
                }
                return Ok((ColumnType::Vector, Some(dim), None, None));
            }
            "smallint" | "int32" => {
                return Err(Error::Sql(format!(
                    "unknown type '{word}': use int (stored as int64)"
                )))
            }
            "real" | "double" | "float" => {
                return Err(Error::Sql(format!("unknown type '{word}': use float64")))
            }
            "char" | "string" | "nvarchar" => {
                return Err(Error::Sql(format!("unknown type '{word}': use text")))
            }
            "datetime" => {
                return Err(Error::Sql(
                    "unknown type 'datetime': use timestamp — it accepts 'YYYY-MM-DD HH:MM:SS' literals".into(),
                ))
            }
            "boolean" => return Err(Error::Sql("unknown type 'boolean': use bool".into())),
            _ => {
                return Err(Error::Sql(format!(
                    "unknown type '{word}': V1 types are bool, int (int64), float64, text, blob, timestamp, date, time, json, vector(N)"
                )))
            }
        };
        Ok((ty, None, None, None))
    }

    fn parse_create_index(&mut self, unique: bool) -> Result<Statement> {
        // Optional index name (accepted for familiarity, derived internally).
        let first = self.ident("index name or ON")?;
        if first.eq_ignore_ascii_case("ON") {
            let table = self.ident("table name")?;
            return self.finish_create_index(table, unique);
        }
        self.expect_kw("ON")?;
        let table = self.ident("table name")?;
        self.finish_create_index(table, unique)
    }

    fn finish_create_index(&mut self, table: String, unique: bool) -> Result<Statement> {
        self.expect(&Tok::LParen, "'('")?;
        let mut columns = vec![self.ident("column name")?];
        while self.eat(&Tok::Comma) {
            columns.push(self.ident("column name")?);
        }
        self.expect(&Tok::RParen, "')'")?;
        Ok(Statement::CreateIndex {
            table,
            columns,
            unique,
        })
    }

    fn parse_insert(&mut self) -> Result<Statement> {
        let mut ignore_unique = self.eat_kw("IGNORE");
        self.expect_kw("INTO")?;
        let table = self.ident("table name")?;
        let mut columns = Vec::new();
        if self.eat(&Tok::LParen) {
            loop {
                columns.push(self.ident("column name")?);
                if self.eat(&Tok::Comma) {
                    continue;
                }
                self.expect(&Tok::RParen, "')' or ','")?;
                break;
            }
        }
        if self.is_kw("SELECT") {
            return Err(self.err_at("INSERT ... SELECT is not supported in V1"));
        }
        self.expect_kw("VALUES")?;
        let mut rows = Vec::new();
        loop {
            self.expect(&Tok::LParen, "'('")?;
            let mut row = Vec::new();
            loop {
                row.push(self.parse_literal()?);
                if self.eat(&Tok::Comma) {
                    continue;
                }
                self.expect(&Tok::RParen, "')' or ','")?;
                break;
            }
            if !columns.is_empty() && row.len() != columns.len() {
                return Err(Error::Sql(format!(
                    "row has {} values but {} columns were listed",
                    row.len(),
                    columns.len()
                )));
            }
            rows.push(row);
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        if self.eat_kw("ON") {
            if !self.eat_kw("CONFLICT") {
                if self.is_kw("DUPLICATE") {
                    return Err(self.err_at(
                        "ON DUPLICATE KEY UPDATE is not supported; use ON CONFLICT DO NOTHING or an explicit transaction",
                    ));
                }
                return Err(self.err_at("expected CONFLICT after ON"));
            }
            self.expect_kw("DO")?;
            self.expect_kw("NOTHING")?;
            ignore_unique = true;
        }
        let mut returning = Vec::new();
        if self.eat_kw("RETURNING") {
            loop {
                if self.eat(&Tok::Star) {
                    if !returning.is_empty() {
                        return Err(self.err_at("RETURNING * cannot be combined with columns"));
                    }
                    returning.push("*".into());
                    break;
                }
                returning.push(self.ident("RETURNING column")?);
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        if self.is_kw("ON") {
            return Err(self.err_at(
                "ON DUPLICATE KEY UPDATE is not supported in V1; SELECT first, then INSERT or UPDATE inside a transaction",
            ));
        }
        Ok(Statement::Insert {
            table,
            columns,
            rows,
            returning,
            ignore_unique,
        })
    }

    fn parse_update(&mut self) -> Result<Statement> {
        let table = self.ident("table name")?;
        self.expect_kw("SET")?;
        let mut sets = Vec::new();
        loop {
            let col = self.ident("column name")?;
            self.expect(&Tok::Eq, "'='")?;
            let value = if matches!(
                self.peek(),
                Some(Lexed { tok: Tok::Ident(word), .. })
                    if !word.eq_ignore_ascii_case("TRUE")
                        && !word.eq_ignore_ascii_case("FALSE")
                        && !word.eq_ignore_ascii_case("NULL")
                        && !word.eq_ignore_ascii_case("CURRENT_TIMESTAMP")
                        && !word.eq_ignore_ascii_case("NOW")
            ) {
                let source = self.ident("source column")?;
                let op = if self.eat(&Tok::Plus) {
                    ArithmeticOp::Add
                } else if self.eat(&Tok::Minus) {
                    ArithmeticOp::Subtract
                } else if self.eat(&Tok::Star) {
                    ArithmeticOp::Multiply
                } else if self.eat(&Tok::Slash) {
                    ArithmeticOp::Divide
                } else {
                    return Err(self.err_at(
                        "SET only accepts literal values or <column> +, -, * or / <literal>",
                    ));
                };
                let right = self.parse_literal()?;
                SetValue::Arithmetic {
                    column: source,
                    op,
                    right,
                }
            } else {
                SetValue::Literal(self.parse_literal()?)
            };
            self.check_no_arith()?;
            sets.push((col, value));
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        let where_clause = self.parse_optional_where()?;
        Ok(Statement::Update {
            table,
            sets,
            where_clause,
        })
    }

    fn parse_delete(&mut self) -> Result<Statement> {
        self.expect_kw("FROM")?;
        let table = self.ident("table name")?;
        let where_clause = self.parse_optional_where()?;
        Ok(Statement::Delete {
            table,
            where_clause,
        })
    }

    fn parse_select(&mut self) -> Result<Statement> {
        if self.eat_kw("DISTINCT") {
            return Err(self.err_at("DISTINCT is not supported in V1"));
        }
        let mut projection = Vec::new();
        loop {
            if self.eat(&Tok::Star) {
                projection.push(SelectItem::Star);
            } else if let Some(func) = self.peek_agg_call() {
                self.pos += 1; // the function name
                let (func, arg, distinct) = self.parse_agg_call(func)?;
                self.check_no_arith()?;
                let alias = if self.eat_kw("AS") {
                    Some(self.ident("alias")?)
                } else {
                    None
                };
                projection.push(SelectItem::Aggregate {
                    func,
                    arg,
                    distinct,
                    alias,
                });
            } else if self.peek_date_trunc() {
                let (trunc, col) = self.parse_date_trunc()?;
                self.check_no_arith()?;
                let alias = if self.eat_kw("AS") {
                    Some(self.ident("alias")?)
                } else {
                    None
                };
                projection.push(SelectItem::DateTrunc { trunc, col, alias });
            } else {
                let col = self.parse_column_ref()?;
                if self.peek().map(|t| &t.tok) == Some(&Tok::LParen) {
                    return Err(self.err_at(
                        "functions are not supported in V1 (aggregates: COUNT, SUM, AVG, MIN, MAX; with GROUP BY, date_trunc)",
                    ));
                }
                self.check_no_arith()?;
                let alias = if self.eat_kw("AS") {
                    Some(self.ident("alias")?)
                } else {
                    None
                };
                projection.push(SelectItem::Column { col, alias });
            }
            if !self.eat(&Tok::Comma) {
                break;
            }
        }
        self.expect_kw("FROM")?;
        let from = self.parse_table_ref()?;
        let mut joins = Vec::new();
        loop {
            let kind = if self.eat_kw("JOIN") {
                JoinKind::Inner
            } else if self.is_kw("INNER") {
                self.eat_kw("INNER");
                self.expect_kw("JOIN")?;
                JoinKind::Inner
            } else if self.is_kw("LEFT") {
                self.eat_kw("LEFT");
                self.eat_kw("OUTER");
                self.expect_kw("JOIN")?;
                JoinKind::Left
            } else if self.is_kw("RIGHT") {
                self.eat_kw("RIGHT");
                self.eat_kw("OUTER");
                self.expect_kw("JOIN")?;
                JoinKind::Right
            } else if self.is_kw("FULL") {
                return Err(self.err_at("FULL OUTER JOIN is not supported in V1"));
            } else if self.is_kw("CROSS") {
                return Err(self.err_at("CROSS JOIN is not supported in V1"));
            } else {
                break;
            };
            let table = self.parse_table_ref()?;
            self.expect_kw("ON")?;
            let on = self.parse_join_on()?;
            joins.push(Join { kind, table, on });
        }
        let where_clause = self.parse_optional_where()?;
        let mut group_by = Vec::new();
        if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            loop {
                group_by.push(if self.peek_date_trunc() {
                    let (trunc, col) = self.parse_date_trunc()?;
                    GroupItem::DateTrunc { trunc, col }
                } else {
                    let col = self.parse_column_ref()?;
                    if self.is(&Tok::LParen) {
                        return Err(self.err_at("GROUP BY only accepts columns and date_trunc"));
                    }
                    GroupItem::Column(col)
                });
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        if group_by.is_empty()
            && projection
                .iter()
                .any(|item| matches!(item, SelectItem::DateTrunc { .. }))
        {
            return Err(self.err_at("date_trunc in the SELECT list requires a GROUP BY"));
        }
        let having = if self.eat_kw("HAVING") {
            Some(self.parse_expr(0, true)?)
        } else {
            None
        };
        for (kw, msg) in [
            ("UNION", "UNION is not supported in V1"),
            ("EXCEPT", "EXCEPT is not supported in V1"),
            ("INTERSECT", "INTERSECT is not supported in V1"),
        ] {
            if self.is_kw(kw) {
                return Err(self.err_at(msg));
            }
        }
        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                if self.peek_agg_call().is_some() {
                    return Err(self.err_at(
                        "ORDER BY cannot use an aggregate call; give it an alias in SELECT and order by the alias",
                    ));
                }
                if self.peek_date_trunc() {
                    return Err(self.err_at(
                        "ORDER BY cannot use date_trunc; give it an alias in SELECT and order by the alias",
                    ));
                }
                let col = self.parse_column_ref()?;
                if self.peek().map(|t| &t.tok) == Some(&Tok::LParen) {
                    return Err(self.err_at(
                        "functions are not supported in ORDER BY; to rank by vector similarity \
                         use search_vector (Rust API or bindings)",
                    ));
                }
                // `COLLATE` sits between the column and ASC/DESC in standard
                // SQL, but accepting it on either side costs nothing and saves
                // a parse error over word order.
                let mut collation = self.parse_collation()?;
                let desc = if self.eat_kw("DESC") {
                    true
                } else {
                    self.eat_kw("ASC");
                    false
                };
                if collation.is_none() {
                    collation = self.parse_collation()?;
                }
                order_by.push(OrderKey {
                    column: col,
                    desc,
                    collation: collation.unwrap_or_default(),
                });
                if !self.eat(&Tok::Comma) {
                    break;
                }
            }
        }
        let mut limit = None;
        let mut offset = None;
        if self.eat_kw("LIMIT") {
            limit = Some(self.parse_limit_value("LIMIT")?);
            // MySQL's `LIMIT offset, count`. The operands are also swapped, so
            // saying "use OFFSET" without saying which is which invites a bug.
            if self.is(&Tok::Comma) {
                return Err(self.err_at(
                    "LIMIT offset, count is not supported; use LIMIT count OFFSET offset (note the order swaps)",
                ));
            }
            if self.eat_kw("OFFSET") {
                offset = Some(self.parse_limit_value("OFFSET")?);
            }
        }
        // Row locking has no meaning here: commits are optimistic and validated
        // at commit time, so there is nothing to reserve up front.
        if self.is_kw("FOR") || self.is_kw("LOCK") {
            return Err(self.err_at(
                "row locking (FOR UPDATE / LOCK IN SHARE MODE) is not supported; commits are optimistic, so retry on Error::Conflict instead",
            ));
        }
        Ok(Statement::Select(Box::new(SelectStmt {
            projection,
            from,
            joins,
            where_clause,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })))
    }

    /// Detects `count(`/`sum(`/`avg(`/`min(`/`max(` at the cursor without
    /// consuming anything.
    fn peek_agg_call(&self) -> Option<AggFunc> {
        let Some(Lexed {
            tok: Tok::Ident(w), ..
        }) = self.peek()
        else {
            return None;
        };
        if self.peek2().map(|t| &t.tok) != Some(&Tok::LParen) {
            return None;
        }
        match w.to_ascii_lowercase().as_str() {
            "count" => Some(AggFunc::Count),
            "sum" => Some(AggFunc::Sum),
            "avg" => Some(AggFunc::Avg),
            "min" => Some(AggFunc::Min),
            "max" => Some(AggFunc::Max),
            _ => None,
        }
    }

    /// Parses the parenthesized argument of an aggregate call; the function
    /// name has already been consumed.
    fn parse_agg_call(&mut self, func: AggFunc) -> Result<(AggFunc, Option<ColumnRef>, bool)> {
        self.expect(&Tok::LParen, "'('")?;
        if self.eat(&Tok::Star) {
            if func != AggFunc::Count {
                return Err(self.err_at("only COUNT accepts *"));
            }
            self.expect(&Tok::RParen, "')'")?;
            return Ok((func, None, false));
        }
        let distinct = self.eat_kw("DISTINCT");
        if distinct && func != AggFunc::Count {
            return Err(self.err_at("only COUNT(DISTINCT column) is supported"));
        }
        let col = self.parse_column_ref()?;
        self.expect(&Tok::RParen, "')'")?;
        Ok((func, Some(col), distinct))
    }

    fn peek_date_trunc(&self) -> bool {
        self.is_kw("date_trunc") && self.peek2().map(|t| &t.tok) == Some(&Tok::LParen)
    }

    /// `date_trunc('unit', column [, 'offset'])`, with the cursor on the name.
    fn parse_date_trunc(&mut self) -> Result<(DateTrunc, ColumnRef)> {
        self.pos += 1;
        self.expect(&Tok::LParen, "'('")?;
        let unit = self.date_trunc_text("the unit as a string, such as 'month'")?;
        self.expect(&Tok::Comma, "','")?;
        let col = self.parse_column_ref()?;
        let offset = if self.eat(&Tok::Comma) {
            Some(self.date_trunc_text("the offset as a string, such as '-05:00'")?)
        } else {
            None
        };
        let trunc = DateTrunc::parse(&unit, offset.as_deref()).map_err(|m| self.err_at(&m))?;
        self.expect(&Tok::RParen, "')'")?;
        Ok((trunc, col))
    }

    fn date_trunc_text(&mut self, what: &str) -> Result<String> {
        match self.next() {
            Some(Lexed {
                tok: Tok::Str(text),
                ..
            }) => Ok(text),
            _ => {
                self.pos = self.pos.saturating_sub(1);
                Err(self.err_at(&format!("date_trunc expects {what}")))
            }
        }
    }

    fn parse_uint(&mut self, what: &str) -> Result<u64> {
        match self.next() {
            Some(Lexed {
                tok: Tok::Int(n), ..
            }) if n >= 0 => Ok(n as u64),
            _ => {
                self.pos = self.pos.saturating_sub(1);
                Err(self.err_at(&format!("{what} expects a non-negative integer")))
            }
        }
    }

    fn parse_limit_value(&mut self, what: &str) -> Result<LimitValue> {
        match self.next() {
            Some(Lexed {
                tok: Tok::Int(n), ..
            }) if n >= 0 => Ok(LimitValue::Literal(n as u64)),
            Some(Lexed {
                tok: Tok::PositionalParam,
                ..
            }) => Ok(LimitValue::PositionalParam),
            Some(Lexed {
                tok: Tok::NamedParam(name),
                ..
            }) => Ok(LimitValue::NamedParam(name)),
            _ => {
                self.pos = self.pos.saturating_sub(1);
                Err(self.err_at(&format!(
                    "{what} expects a non-negative integer or parameter"
                )))
            }
        }
    }

    fn parse_table_ref(&mut self) -> Result<TableRef> {
        if self.peek().map(|t| &t.tok) == Some(&Tok::LParen) {
            return Err(self.err_at("subqueries are not supported in V1"));
        }
        let name = self.ident("table name")?;
        let alias = if self.eat_kw("AS") {
            Some(self.ident("alias")?)
        } else if let Some(Lexed {
            tok: Tok::Ident(w), ..
        }) = self.peek()
        {
            if RESERVED.iter().any(|r| w.eq_ignore_ascii_case(r)) {
                None
            } else {
                let w = w.clone();
                self.pos += 1;
                Some(w)
            }
        } else {
            None
        };
        Ok(TableRef { name, alias })
    }

    fn parse_join_on(&mut self) -> Result<(ColumnRef, ColumnRef)> {
        let expr = self.parse_expr(0, false)?;
        match expr {
            Expr::Cmp {
                left: Operand::Col(l),
                op: CmpOp::Eq,
                right: Operand::Col(r),
            } => Ok((l, r)),
            _ => Err(Error::Sql(
                "ON only supports a single column equality (a.x = b.y) in V1; put extra filters in WHERE"
                    .into(),
            )),
        }
    }

    fn parse_optional_where(&mut self) -> Result<Option<Expr>> {
        if self.eat_kw("WHERE") {
            Ok(Some(self.parse_expr(0, false)?))
        } else {
            Ok(None)
        }
    }

    // --- expressions -----------------------------------------------------------
    // `allow_agg` is true only inside HAVING: aggregate calls anywhere else
    // are rejected with a pointed message.

    fn parse_expr(&mut self, depth: u32, allow_agg: bool) -> Result<Expr> {
        self.guard(depth)?;
        let first = self.parse_and(depth + 1, allow_agg)?;
        if !self.eat_kw("OR") {
            return Ok(first);
        }
        let mut terms = vec![first];
        loop {
            self.count_term()?;
            terms.push(self.parse_and(depth + 1, allow_agg)?);
            if !self.eat_kw("OR") {
                break;
            }
        }
        Ok(Expr::Or(terms))
    }

    fn parse_and(&mut self, depth: u32, allow_agg: bool) -> Result<Expr> {
        self.guard(depth)?;
        let first = self.parse_not(depth + 1, allow_agg)?;
        if !self.eat_kw("AND") {
            return Ok(first);
        }
        let mut terms = vec![first];
        loop {
            self.count_term()?;
            terms.push(self.parse_not(depth + 1, allow_agg)?);
            if !self.eat_kw("AND") {
                break;
            }
        }
        Ok(Expr::And(terms))
    }

    fn count_term(&mut self) -> Result<()> {
        self.expr_terms += 1;
        if self.expr_terms >= MAX_EXPR_TERMS {
            return Err(Error::Sql(format!(
                "too many predicate terms (limit {MAX_EXPR_TERMS}); \
                 use fewer conditions or an IN list"
            )));
        }
        Ok(())
    }

    fn parse_not(&mut self, depth: u32, allow_agg: bool) -> Result<Expr> {
        self.guard(depth)?;
        if self.eat_kw("NOT") {
            return Ok(Expr::Not(Box::new(self.parse_not(depth + 1, allow_agg)?)));
        }
        self.parse_predicate(depth + 1, allow_agg)
    }

    fn parse_predicate(&mut self, depth: u32, allow_agg: bool) -> Result<Expr> {
        self.guard(depth)?;
        if self.peek().map(|t| &t.tok) == Some(&Tok::LParen) {
            if let Some(Lexed {
                tok: Tok::Ident(w), ..
            }) = self.peek2()
            {
                if w.eq_ignore_ascii_case("SELECT") {
                    return Err(self.err_at("subqueries are not supported in V1"));
                }
            }
            self.pos += 1;
            let inner = self.parse_expr(depth + 1, allow_agg)?;
            self.expect(&Tok::RParen, "')'")?;
            return Ok(inner);
        }
        let left = self.parse_operand(allow_agg)?;
        self.check_no_arith()?;

        // IS [NOT] NULL and [NOT] IN need a column on the left.
        if self.eat_kw("IS") {
            let negated = self.eat_kw("NOT");
            self.expect_kw("NULL")?;
            match left {
                Operand::Col(col) => return Ok(Expr::IsNull { col, negated }),
                _ => {
                    return Err(self.err_at("IS NULL applies to a column"));
                }
            }
        }
        let negated_in = if self.is_kw("NOT") {
            // lookahead: NOT IN
            if let Some(Lexed {
                tok: Tok::Ident(w), ..
            }) = self.peek2()
            {
                if w.eq_ignore_ascii_case("IN") {
                    self.pos += 2;
                    true
                } else {
                    return Err(self.err_at("unexpected NOT"));
                }
            } else {
                return Err(self.err_at("unexpected NOT"));
            }
        } else if self.eat_kw("IN") {
            false
        } else {
            // plain comparison
            let op = match self.next().map(|t| t.tok) {
                Some(Tok::Eq) => CmpOp::Eq,
                Some(Tok::Neq) => CmpOp::Neq,
                Some(Tok::Lt) => CmpOp::Lt,
                Some(Tok::Le) => CmpOp::Le,
                Some(Tok::Gt) => CmpOp::Gt,
                Some(Tok::Ge) => CmpOp::Ge,
                _ => {
                    self.pos = self.pos.saturating_sub(1);
                    if self.is_kw("LIKE") {
                        return Err(self.err_at("LIKE is not supported in V1"));
                    }
                    if self.is_kw("BETWEEN") {
                        return Err(self.err_at("BETWEEN is not supported in V1; use >= AND <="));
                    }
                    return Err(self.err_at("expected a comparison operator"));
                }
            };
            let right = self.parse_operand(allow_agg)?;
            self.check_no_arith()?;
            return Ok(Expr::Cmp { left, op, right });
        };
        // IN list
        let col = match left {
            Operand::Col(c) => c,
            _ => return Err(self.err_at("IN applies to a column")),
        };
        self.expect(&Tok::LParen, "'('")?;
        if self.is_kw("SELECT") {
            return Err(self.err_at("subqueries are not supported in V1"));
        }
        let mut list = Vec::new();
        loop {
            list.push(self.parse_literal()?);
            if self.eat(&Tok::Comma) {
                continue;
            }
            self.expect(&Tok::RParen, "')' or ','")?;
            break;
        }
        Ok(Expr::InList {
            col,
            list,
            negated: negated_in,
        })
    }

    fn parse_operand(&mut self, allow_agg: bool) -> Result<Operand> {
        if let Some(func) = self.peek_agg_call() {
            if !allow_agg {
                return Err(
                    self.err_at("aggregates are only allowed in the SELECT list and HAVING")
                );
            }
            self.pos += 1;
            let (func, arg, distinct) = self.parse_agg_call(func)?;
            return Ok(Operand::Agg {
                func,
                arg,
                distinct,
            });
        }
        match self.peek().map(|t| t.tok.clone()) {
            Some(Tok::Ident(w)) => {
                if w.eq_ignore_ascii_case("TRUE") {
                    self.pos += 1;
                    Ok(Operand::Lit(Literal::Bool(true)))
                } else if w.eq_ignore_ascii_case("FALSE") {
                    self.pos += 1;
                    Ok(Operand::Lit(Literal::Bool(false)))
                } else if w.eq_ignore_ascii_case("NULL") {
                    self.pos += 1;
                    Ok(Operand::Lit(Literal::Null))
                } else {
                    let col = self.parse_column_ref()?;
                    if self.peek().map(|t| &t.tok) == Some(&Tok::LParen) {
                        if col.table.is_none() && col.column.eq_ignore_ascii_case("date_trunc") {
                            return Err(self.err_at(
                                "date_trunc is only supported in SELECT and GROUP BY; in WHERE, compare the column with a range (at >= '2026-01-01' AND at < '2026-02-01')",
                            ));
                        }
                        return Err(self.err_at("functions are not supported in V1"));
                    }
                    Ok(Operand::Col(col))
                }
            }
            // `(SELECT ...)` where a value belongs: name it, because
            // "expected a literal value" does not tell a reader what is wrong.
            Some(Tok::LParen) if self.peek2().is_some_and(is_select_kw) => {
                Err(self.err_at("subqueries are not supported in V1; run two queries instead"))
            }
            _ => Ok(Operand::Lit(self.parse_literal()?)),
        }
    }

    /// `COLLATE <name>`, optionally quoted as a string the way MySQL writes it.
    fn parse_collation(&mut self) -> Result<Option<crate::collate::Collation>> {
        if !self.eat_kw("COLLATE") {
            return Ok(None);
        }
        let name = match self.next() {
            Some(Lexed {
                tok: Tok::Ident(w), ..
            }) => w,
            Some(Lexed {
                tok: Tok::Str(s), ..
            }) => s,
            _ => {
                self.pos = self.pos.saturating_sub(1);
                return Err(self.err_at("expected a collation name after COLLATE"));
            }
        };
        match crate::collate::Collation::parse(&name) {
            Some(collation) => Ok(Some(collation)),
            None => {
                self.pos = self.pos.saturating_sub(1);
                Err(self.err_at(&format!(
                    "unknown collation '{name}'; V1 has 'unicode' (base letter, then accent, \
                     then case) and 'binary' (raw UTF-8 bytes)"
                )))
            }
        }
    }

    fn parse_column_ref(&mut self) -> Result<ColumnRef> {
        let first = self.ident("column name")?;
        if self.peek().map(|t| &t.tok) == Some(&Tok::Dot) {
            self.pos += 1;
            if self.peek().map(|t| &t.tok) == Some(&Tok::Star) {
                return Err(self.err_at("qualified star (t.*) is not supported in V1"));
            }
            let column = self.ident("column name after '.'")?;
            Ok(ColumnRef {
                table: Some(first),
                column,
            })
        } else {
            Ok(ColumnRef {
                table: None,
                column: first,
            })
        }
    }

    fn parse_literal(&mut self) -> Result<Literal> {
        match self.next() {
            Some(Lexed {
                tok: Tok::Int(n), ..
            }) => Ok(Literal::Int(n)),
            Some(Lexed {
                tok: Tok::Float(f), ..
            }) => Ok(Literal::Float(f)),
            Some(Lexed {
                tok: Tok::Str(s), ..
            }) => Ok(Literal::Str(s)),
            Some(Lexed {
                tok: Tok::Blob(b), ..
            }) => Ok(Literal::Blob(b)),
            Some(Lexed {
                tok: Tok::PositionalParam,
                ..
            }) => Ok(Literal::PositionalParam),
            Some(Lexed {
                tok: Tok::NamedParam(name),
                ..
            }) => Ok(Literal::NamedParam(name)),
            Some(Lexed {
                tok: Tok::Minus, ..
            }) => match self.next() {
                Some(Lexed {
                    tok: Tok::Int(n), ..
                }) => Ok(Literal::Int(-n)),
                Some(Lexed {
                    tok: Tok::Float(f), ..
                }) => Ok(Literal::Float(-f)),
                _ => {
                    self.pos = self.pos.saturating_sub(1);
                    Err(self.err_at("expected a number after '-'"))
                }
            },
            Some(Lexed {
                tok: Tok::Ident(w), ..
            }) => {
                if w.eq_ignore_ascii_case("TRUE") {
                    Ok(Literal::Bool(true))
                } else if w.eq_ignore_ascii_case("FALSE") {
                    Ok(Literal::Bool(false))
                } else if w.eq_ignore_ascii_case("NULL") {
                    Ok(Literal::Null)
                } else if w.eq_ignore_ascii_case("CURRENT_TIMESTAMP") {
                    Ok(Literal::CurrentTimestamp)
                } else if w.eq_ignore_ascii_case("NOW") {
                    self.expect(&Tok::LParen, "'(' after NOW")?;
                    self.expect(&Tok::RParen, "')' after NOW(")?;
                    Ok(Literal::CurrentTimestamp)
                } else {
                    self.pos -= 1;
                    Err(self.err_at("expected a literal value"))
                }
            }
            _ => {
                self.pos = self.pos.saturating_sub(1);
                Err(self.err_at("expected a literal value"))
            }
        }
    }

    fn check_no_arith(&self) -> Result<()> {
        match self.peek().map(|t| &t.tok) {
            Some(Tok::Plus) | Some(Tok::Minus) | Some(Tok::Slash) | Some(Tok::Percent)
            | Some(Tok::Star) => Err(self.err_at(
                "arithmetic expressions are not supported in V1; compute in the application",
            )),
            _ => Ok(()),
        }
    }

    fn guard(&self, depth: u32) -> Result<()> {
        if depth > MAX_EXPR_DEPTH {
            Err(Error::Sql("expression too deeply nested".into()))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;

    #[test]
    fn repeated_sql_uses_a_fresh_clone_from_the_bounded_cache() {
        let sql = "SELECT n FROM cache_probe WHERE n = %s /* parse-cache-test */";
        let before = PARSE_CACHE_HITS.load(std::sync::atomic::Ordering::Relaxed);
        let mut first = parse_cached(sql).unwrap();
        let second = parse_cached(sql).unwrap();
        assert!(PARSE_CACHE_HITS.load(std::sync::atomic::Ordering::Relaxed) > before);

        // Mutating/binding one returned AST must not mutate the cached copy.
        if let Statement::Select(select) = &mut first {
            select.limit = Some(LimitValue::Literal(1));
        }
        assert_ne!(format!("{first:?}"), format!("{second:?}"));
    }
}
