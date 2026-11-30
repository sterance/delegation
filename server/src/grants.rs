//! Loans of clients to other users: the `client_grants` rows. Who may lend,
//! change or end a loan, and what a loan allows, is decided in `access.rs`;
//! this module only reads and writes the rows.

use crate::db::now_ts;
use anyhow::Result;
use rusqlite::{Connection, ErrorCode, OptionalExtension};
use serde::Serialize;
use uuid::Uuid;

/// A user, as the dashboard names them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UserRef {
    pub user_id: String,
    pub username: String,
}

/// One client lent to one user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Loan {
    pub grant_id: String,
    #[serde(skip)]
    pub client_id: String,
    pub borrower: UserRef,
    /// It also takes the borrower's pooled and Auto jobs.
    pub pool: bool,
    pub created_at: String,
}

const LOAN_COLUMNS: &str = "g.id, g.client_id, g.borrower_user_id, u.username, g.pool, g.created_at
    FROM client_grants g JOIN users u ON u.id = g.borrower_user_id";

fn loan_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Loan> {
    Ok(Loan {
        grant_id: r.get(0)?,
        client_id: r.get(1)?,
        borrower: UserRef {
            user_id: r.get(2)?,
            username: r.get(3)?,
        },
        pool: r.get(4)?,
        created_at: r.get(5)?,
    })
}

/// Every loan of these clients, oldest first within each client.
pub fn loans_on(conn: &Connection, client_ids: &[&str]) -> Result<Vec<Loan>> {
    if client_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; client_ids.len()].join(", ");
    let mut stmt = conn.prepare(&format!(
        "SELECT {LOAN_COLUMNS} WHERE g.client_id IN ({placeholders})
         ORDER BY g.client_id, g.created_at, u.username"
    ))?;
    let loans = stmt
        .query_map(rusqlite::params_from_iter(client_ids), loan_from_row)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(loans)
}

pub fn get_grant(conn: &Connection, grant_id: &str) -> Result<Option<Loan>> {
    Ok(conn
        .query_row(
            &format!("SELECT {LOAN_COLUMNS} WHERE g.id = ?1"),
            [grant_id],
            loan_from_row,
        )
        .optional()?)
}

pub enum Lent {
    Created(Loan),
    /// It's already lent to that user.
    AlreadyLent,
}

/// Lends `client_id` to `borrower_user_id`. The caller has checked that
/// the lender may, and that the borrower is someone it makes sense to lend
/// to (`access::allows(…, Lend)`, and not the owner or the admin).
pub fn lend(conn: &Connection, client_id: &str, borrower_user_id: &str, pool: bool) -> Result<Lent> {
    let id = Uuid::new_v4().to_string();
    let inserted = conn.execute(
        "INSERT INTO client_grants (id, client_id, borrower_user_id, pool, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        (&id, client_id, borrower_user_id, pool, now_ts()),
    );
    match inserted {
        Ok(_) => {}
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == ErrorCode::ConstraintViolation
                && e.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE =>
        {
            return Ok(Lent::AlreadyLent)
        }
        Err(e) => return Err(e.into()),
    }
    let loan = get_grant(conn, &id)?.ok_or_else(|| anyhow::anyhow!("loan {id} vanished as it was made"))?;
    Ok(Lent::Created(loan))
}

/// Returns false if there's no such loan.
pub fn set_pool(conn: &Connection, grant_id: &str, pool: bool) -> Result<bool> {
    Ok(conn.execute("UPDATE client_grants SET pool = ?1 WHERE id = ?2", (pool, grant_id))? > 0)
}

/// Returns false if there's no such loan.
pub fn end_loan(conn: &Connection, grant_id: &str) -> Result<bool> {
    Ok(conn.execute("DELETE FROM client_grants WHERE id = ?1", [grant_id])? > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::{add_client, add_user, memory_db};

    #[test]
    fn lending_changing_and_ending_a_loan() {
        let db = memory_db();
        let carol = add_user(&db, "carol", "user");
        let alice = add_user(&db, "alice", "user");
        let bob = add_user(&db, "bob", "user");
        add_client(&db, "c1", &carol);
        add_client(&db, "c2", &carol);
        db.blocking(|c| {
            let Lent::Created(loan) = lend(c, "c1", &alice, true)? else {
                panic!("should lend");
            };
            assert_eq!(loan.borrower.username, "alice");
            assert!(loan.pool);
            assert!(matches!(lend(c, "c1", &alice, false)?, Lent::AlreadyLent));
            let Lent::Created(to_bob) = lend(c, "c1", &bob, false)? else {
                panic!("should lend");
            };
            assert!(loans_on(c, &[])?.is_empty());
            assert_eq!(loans_on(c, &["c1", "c2"])?.len(), 2);
            assert!(loans_on(c, &["c2"])?.is_empty());

            assert!(set_pool(c, &to_bob.grant_id, true)?);
            assert!(get_grant(c, &to_bob.grant_id)?.unwrap().pool);
            assert!(!set_pool(c, "nope", true)?);

            assert!(end_loan(c, &loan.grant_id)?);
            assert!(!end_loan(c, &loan.grant_id)?);
            assert!(get_grant(c, &loan.grant_id)?.is_none());
            assert!(matches!(lend(c, "c1", &alice, true)?, Lent::Created(_)), "lent again");
            Ok(())
        })
        .unwrap();
    }
}
