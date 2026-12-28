//! The EliteSQL SQL dialect: a deliberately small V1 subset.
//!
//! Supported: CREATE TABLE, CREATE [UNIQUE] INDEX, INSERT (column list +
//! VALUES), SELECT with WHERE / INNER / LEFT / RIGHT JOIN / ORDER BY /
//! LIMIT / OFFSET, GROUP BY over columns or `date_trunc`, UPDATE ... SET literal, DELETE. Everything else is
//! rejected at parse time with an explicit "not supported in V1" error.
//!
//! Decision log: the parser is hand-written recursive descent rather than a
//! restricted `sqlparser-rs`. The subset is small and closed, error messages
//! stay under our control, no new dependency enters the core, and the parser
//! is bounded (expression depth guard) so fuzzing cannot overflow the stack.

mod ast;
mod date_trunc;
mod exec;
mod lexer;
mod parser;

pub(crate) use exec::cmp_vals;
pub(crate) use exec::{
    execute, execute_cursor, execute_cursor_named, execute_cursor_positional, execute_named,
    execute_named_bounded, execute_positional, execute_positional_bounded, execute_txn,
    execute_txn_named, execute_txn_named_bounded, execute_txn_positional,
    execute_txn_positional_bounded,
};
pub use exec::{QueryCursor, QueryOutput};

/// What a SQL statement does to the database, for callers that authorize
/// statements before running them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementKind {
    /// SELECT and EXPLAIN: changes nothing.
    Read,
    /// INSERT, UPDATE and DELETE: changes rows.
    Write,
    /// CREATE, ALTER and DROP: changes tables or indexes.
    Schema,
}

/// Classifies `sql` with the same parser that executes it, so comments, case
/// or spacing cannot disguise a statement. Nothing runs.
pub fn statement_kind(sql: &str) -> crate::Result<StatementKind> {
    use ast::Statement;
    // No wildcard arm: a new statement must be classified to compile.
    Ok(match parser::parse_cached(sql)? {
        Statement::Select(_) | Statement::Explain(_) => StatementKind::Read,
        Statement::Insert { .. } | Statement::Update { .. } | Statement::Delete { .. } => {
            StatementKind::Write
        }
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::DropTable { .. }
        | Statement::DropIndex { .. }
        | Statement::AddColumn { .. }
        | Statement::DropColumn { .. }
        | Statement::RenameTable { .. }
        | Statement::RenameColumn { .. } => StatementKind::Schema,
    })
}

#[cfg(test)]
mod tests {
    use super::{statement_kind, StatementKind};

    #[test]
    fn statements_are_classified_by_what_they_change() {
        for (kind, statements) in [
            (
                StatementKind::Read,
                &["SELECT n FROM t", "EXPLAIN SELECT n FROM t"][..],
            ),
            (
                StatementKind::Write,
                &[
                    "INSERT INTO t (n) VALUES (1)",
                    "UPDATE t SET n = 1",
                    "DELETE FROM t",
                ],
            ),
            (
                StatementKind::Schema,
                &[
                    "CREATE TABLE t (n int)",
                    "CREATE INDEX ON t (n)",
                    "DROP TABLE t",
                    "  dRoP\n table IF EXISTS t",
                    "DROP INDEX ON t (n)",
                    "ALTER TABLE t ADD COLUMN m int",
                    "ALTER TABLE t DROP COLUMN n",
                    "ALTER TABLE t RENAME TO u",
                    "ALTER TABLE t RENAME COLUMN n TO m",
                ],
            ),
        ] {
            for sql in statements {
                assert_eq!(statement_kind(sql).unwrap(), kind, "{sql}");
            }
        }
        assert!(statement_kind("SELECT n FROM t; DROP TABLE t").is_err());
    }
}
