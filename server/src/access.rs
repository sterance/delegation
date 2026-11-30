//! Every authorization decision about clients, in one place. Handlers ask
//! here; they never compare owners, borrowers or roles themselves.
//!
//! Access decides **where** a job may run, never **whether** it can jump the
//! queue. The admin may use and pool every client, but the admin's jobs wait
//! in the same FIFO queue as everyone else's, never pre-empt a running
//! attempt, and take a client only when it has a free slot. Nothing in the
//! scheduler looks at the role.
//!
//! A client can be lent by its owner to other users (`client_grants`, one
//! row per client and borrower). A borrower may chat with it and see its
//! card, but not rename, delete or lend it, or change its models or
//! runtime. Each loan's `pool` flag says whether it also takes the
//! borrower's pooled and Auto jobs; `Pool` is kept apart from `Use` for
//! exactly that. Only the owner may lend (the admin may revoke any loan,
//! through `Manage`, but not lend someone else's machine):
//!
//! |          | View | Use | Pool      | Manage | Lend |
//! |----------|------|-----|-----------|--------|------|
//! | Owner    | ✓    | ✓   | ✓         | ✓      | ✓    |
//! | Admin    | ✓    | ✓   | ✓         | ✓      | ✗    |
//! | Borrower | ✓    | ✓   | if `pool` | ✗      | ✗    |
//!
//! Lending extends [`VISIBLE_CLIENTS`] with one join, so everything that
//! lists clients through here (the dashboard, the chat picker, the Auto
//! list, the scheduler) sees borrowed clients without knowing about loans.
//! The scheduler asks [`placement_clients`] again at every placement, so a
//! revoked loan (or a loan whose `pool` flag is switched off) stops new
//! placements on the client at once. An attempt already running there
//! finishes: access decides where a job may start, never whether it runs.

use crate::auth::User;
use crate::db::{ClientListRow, CLIENT_LIST_COLUMNS};
use crate::grants::Loan;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};
use serde::{Serialize, Serializer};

/// Why a user may see a client at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAccess {
    /// The site admin, for a client someone else owns.
    Admin,
    Owner,
    /// Lent to this user. `pool`: the loan also takes their pooled and Auto
    /// jobs.
    Borrower {
        pool: bool,
    },
}

/// The dashboard reads it as a plain string: `"admin"`, `"owner"` or
/// `"borrower"`.
impl Serialize for ClientAccess {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            ClientAccess::Admin => "admin",
            ClientAccess::Owner => "owner",
            ClientAccess::Borrower { .. } => "borrower",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAction {
    View,
    /// Chat with it.
    Use,
    /// Have it take the user's pooled and Auto jobs ("any client"). An
    /// ordinary user's pool is their own clients plus those lent to them
    /// with `pool` on; the admin's is every client in the deployment. Kept
    /// apart from `Use` so a borrower can chat with a client without it
    /// taking their pooled jobs.
    Pool,
    /// Rename or delete it, change its models or runtime, end any loan of it.
    Manage,
    /// Lend it to someone, or change a loan's `pool` flag. Only the owner.
    Lend,
}

/// None means the user may not see the client at all (answer 404). Owner
/// first, then Admin, then a loan, so a stray grant to the owner or the
/// admin changes nothing.
pub fn client_access(user: &User, client: &ClientListRow) -> Option<ClientAccess> {
    if client.owner_user_id == user.id {
        Some(ClientAccess::Owner)
    } else if user.is_admin() {
        Some(ClientAccess::Admin)
    } else {
        client
            .grant
            .as_ref()
            .map(|grant| ClientAccess::Borrower { pool: grant.pool })
    }
}

pub fn allows(access: ClientAccess, action: ClientAction) -> bool {
    // No `_` arm on `access`: a new variant must decide every action.
    match (access, action) {
        (ClientAccess::Owner, _) => true,
        // Lending someone's machine to a third party is their decision.
        (ClientAccess::Admin, ClientAction::Lend) => false,
        // Otherwise the admin has access to everything, pooling included.
        (ClientAccess::Admin, _) => true,
        (ClientAccess::Borrower { .. }, ClientAction::View | ClientAction::Use) => true,
        (ClientAccess::Borrower { pool }, ClientAction::Pool) => pool,
        (ClientAccess::Borrower { .. }, ClientAction::Manage | ClientAction::Lend) => false,
    }
}

/// Whether `user` may end `loan`: revoke it (with `Manage` on its client:
/// the owner or the admin) or give it back (its borrower). `client` is the
/// loan's client as `user` sees it, None if they can't.
pub fn may_end_loan(user: &User, client: Option<&ClientListRow>, loan: &Loan) -> bool {
    if loan.borrower.user_id == user.id {
        return true;
    }
    client
        .filter(|c| c.client_id == loan.client_id)
        .and_then(|c| client_access(user, c))
        .is_some_and(|access| allows(access, ClientAction::Manage))
}

/// A client a user's jobs might be placed on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementClient {
    pub client_id: String,
    /// What the dashboard calls it.
    pub label: String,
    /// A job pinned to it may run there.
    pub can_use: bool,
    /// It's in the user's pool.
    pub can_pool: bool,
}

/// Every client `user_id`'s jobs may be placed on, for the scheduler, which
/// asks again at each placement so a change in access (a deleted client, a
/// revoked loan, a loan's `pool` switched off) takes effect on the next one. None if the user no
/// longer exists.
pub fn placement_clients(conn: &Connection, user_id: &str) -> Result<Option<Vec<PlacementClient>>> {
    let Some(row) = crate::auth::store::find_by_id(conn, user_id)? else {
        return Ok(None);
    };
    let user = row.user;
    let clients = visible_clients(conn, &user)?
        .into_iter()
        .filter_map(|client| {
            let access = client_access(&user, &client)?;
            Some(PlacementClient {
                can_use: allows(access, ClientAction::Use),
                can_pool: allows(access, ClientAction::Pool),
                client_id: client.client_id,
                label: client.friendly_name,
            })
        })
        .collect();
    Ok(Some(clients))
}

/// "Clients this user can see": the admin sees all, everyone else their
/// own and those lent to them. `UNIQUE (client_id, borrower_user_id)` makes
/// the loan join add at most one row per client.
const VISIBLE_CLIENTS: &str = "FROM clients c
    JOIN users u ON u.id = c.owner_user_id
    LEFT JOIN client_grants g ON g.client_id = c.client_id AND g.borrower_user_id = ?2
    WHERE (?1 OR c.owner_user_id = ?2 OR g.id IS NOT NULL)";

/// Every client `user` can see: their own newest first, then those lent to
/// them.
pub fn visible_clients(conn: &Connection, user: &User) -> Result<Vec<ClientListRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {CLIENT_LIST_COLUMNS} {VISIBLE_CLIENTS}
         ORDER BY (g.id IS NOT NULL), c.enrolled_at DESC, c.client_id"
    ))?;
    let rows = stmt
        .query_map((user.is_admin(), &user.id), ClientListRow::from_row)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// One client, if `user` can see it.
pub fn visible_client(conn: &Connection, user: &User, client_id: &str) -> Result<Option<ClientListRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {CLIENT_LIST_COLUMNS} {VISIBLE_CLIENTS} AND c.client_id = ?3"),
            (user.is_admin(), &user.id, client_id),
            ClientListRow::from_row,
        )
        .optional()?)
}

/// The outcome of checking one action on one client.
pub enum Check {
    Allowed(Box<ClientListRow>),
    /// Visible, but this action isn't allowed (403).
    Denied,
    /// Not visible (404).
    Hidden,
}

pub fn check(conn: &Connection, user: &User, client_id: &str, action: ClientAction) -> Result<Check> {
    let Some(row) = visible_client(conn, user, client_id)? else {
        return Ok(Check::Hidden);
    };
    Ok(match client_access(user, &row) {
        None => Check::Hidden,
        Some(access) if allows(access, action) => Check::Allowed(Box::new(row)),
        Some(_) => Check::Denied,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Role;
    use crate::db::tests::{add_client, add_user, memory_db};

    fn user(id: &str, role: Role) -> User {
        User {
            id: id.into(),
            username: id.into(),
            role,
        }
    }

    #[test]
    fn the_admin_sees_everything_and_users_only_their_own() {
        let db = memory_db();
        let admin_id = add_user(&db, "admin", "admin");
        let alice_id = add_user(&db, "alice", "user");
        let bob_id = add_user(&db, "bob", "user");
        add_client(&db, "a1", &alice_id);
        add_client(&db, "b1", &bob_id);
        add_client(&db, "z1", &admin_id);
        let admin = user(&admin_id, Role::Admin);
        let alice = user(&alice_id, Role::User);

        db.blocking(|c| {
            let ids = |rows: Vec<ClientListRow>| {
                let mut ids: Vec<String> = rows.into_iter().map(|r| r.client_id).collect();
                ids.sort();
                ids
            };
            assert_eq!(ids(visible_clients(c, &admin)?), vec!["a1", "b1", "z1"]);
            assert_eq!(ids(visible_clients(c, &alice)?), vec!["a1"]);
            assert!(visible_client(c, &alice, "b1")?.is_none());

            let a1 = visible_client(c, &admin, "a1")?.unwrap();
            assert_eq!(a1.owner_username, "alice");
            assert_eq!(client_access(&admin, &a1), Some(ClientAccess::Admin));
            assert_eq!(client_access(&alice, &a1), Some(ClientAccess::Owner));
            let b1 = visible_client(c, &admin, "b1")?.unwrap();
            assert_eq!(client_access(&alice, &b1), None);
            let z1 = visible_client(c, &admin, "z1")?.unwrap();
            assert_eq!(client_access(&admin, &z1), Some(ClientAccess::Owner));

            assert!(matches!(check(c, &alice, "b1", ClientAction::View)?, Check::Hidden));
            assert!(matches!(
                check(c, &alice, "a1", ClientAction::Manage)?,
                Check::Allowed(_)
            ));
            assert!(matches!(check(c, &admin, "b1", ClientAction::Use)?, Check::Allowed(_)));
            Ok(())
        })
        .unwrap();
    }

    const ACTIONS: [ClientAction; 5] = [
        ClientAction::View,
        ClientAction::Use,
        ClientAction::Pool,
        ClientAction::Manage,
        ClientAction::Lend,
    ];

    #[test]
    fn owners_may_do_everything_and_the_admin_everything_but_lend() {
        for action in ACTIONS {
            assert!(allows(ClientAccess::Owner, action));
            assert_eq!(allows(ClientAccess::Admin, action), action != ClientAction::Lend);
        }
        assert!(allows(ClientAccess::Admin, ClientAction::Pool));
    }

    #[test]
    fn borrowers_may_view_and_use_and_pool_only_if_the_loan_says_so() {
        for pool in [true, false] {
            let borrower = ClientAccess::Borrower { pool };
            let allowed: Vec<ClientAction> = ACTIONS.into_iter().filter(|&a| allows(borrower, a)).collect();
            let mut expected = vec![ClientAction::View, ClientAction::Use];
            if pool {
                expected.push(ClientAction::Pool);
            }
            assert_eq!(allowed, expected, "pool: {pool}");
        }
        assert_eq!(
            serde_json::to_value(ClientAccess::Borrower { pool: true }).unwrap(),
            "borrower"
        );
        assert_eq!(serde_json::to_value(ClientAccess::Admin).unwrap(), "admin");
    }

    /// The admin, Carol (who owns c1 and c2), Alice and Bob.
    fn carol_and_friends() -> (crate::db::Db, User, User, User, User) {
        let db = memory_db();
        let admin_id = add_user(&db, "admin", "admin");
        let carol_id = add_user(&db, "carol", "user");
        let alice_id = add_user(&db, "alice", "user");
        let bob_id = add_user(&db, "bob", "user");
        add_client(&db, "c1", &carol_id);
        add_client(&db, "c2", &carol_id);
        (
            db,
            user(&admin_id, Role::Admin),
            user(&carol_id, Role::User),
            user(&alice_id, Role::User),
            user(&bob_id, Role::User),
        )
    }

    fn ids(rows: Vec<ClientListRow>) -> Vec<String> {
        rows.into_iter().map(|r| r.client_id).collect()
    }

    fn lend(c: &Connection, client_id: &str, to: &User, pool: bool) -> Loan {
        match crate::grants::lend(c, client_id, &to.id, pool).unwrap() {
            crate::grants::Lent::Created(loan) => loan,
            crate::grants::Lent::AlreadyLent => panic!("already lent"),
        }
    }

    #[test]
    fn a_borrower_sees_the_lent_client_and_nobody_else_does() {
        let (db, admin, carol, alice, bob) = carol_and_friends();
        add_client(&db, "a1", &alice.id);
        db.blocking(|c| {
            let admins_before = ids(visible_clients(c, &admin)?);
            let loan = lend(c, "c1", &alice, true);

            // Her own first, then the borrowed one.
            assert_eq!(ids(visible_clients(c, &alice)?), vec!["a1", "c1"]);
            let c1 = visible_client(c, &alice, "c1")?.expect("visible to the borrower");
            assert_eq!(c1.owner_username, "carol");
            assert_eq!(c1.grant.as_ref().map(|g| g.id.as_str()), Some(loan.grant_id.as_str()));
            assert_eq!(client_access(&alice, &c1), Some(ClientAccess::Borrower { pool: true }));
            assert!(visible_client(c, &alice, "c2")?.is_none());
            assert!(matches!(check(c, &alice, "c1", ClientAction::Use)?, Check::Allowed(_)));
            assert!(matches!(check(c, &alice, "c1", ClientAction::Manage)?, Check::Denied));
            assert!(matches!(check(c, &alice, "c1", ClientAction::Lend)?, Check::Denied));

            assert!(visible_clients(c, &bob)?.is_empty());
            assert!(visible_client(c, &bob, "c1")?.is_none());
            assert_eq!(
                ids(visible_clients(c, &admin)?),
                admins_before,
                "the admin's view is unchanged"
            );
            assert_eq!(ids(visible_clients(c, &carol)?).len(), 2);
            let mine = visible_client(c, &carol, "c1")?.unwrap();
            assert!(mine.grant.is_none(), "the join is the viewer's own loan");
            assert!(matches!(check(c, &admin, "c1", ClientAction::Lend)?, Check::Denied));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_loans_pool_flag_decides_whether_it_joins_the_borrowers_pool() {
        let (db, _, _, alice, bob) = carol_and_friends();
        db.blocking(|c| {
            lend(c, "c1", &alice, true);
            lend(c, "c2", &bob, false);
            let alices = placement_clients(c, &alice.id)?.unwrap();
            assert_eq!(alices.len(), 1);
            assert!(alices[0].can_use && alices[0].can_pool);
            let bobs = placement_clients(c, &bob.id)?.unwrap();
            assert_eq!(bobs.len(), 1);
            assert!(bobs[0].can_use && !bobs[0].can_pool);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn ending_the_loan_or_deleting_the_client_or_borrower_takes_it_away() {
        let (db, _, carol, alice, bob) = carol_and_friends();
        db.blocking(|c| {
            let loan = lend(c, "c1", &alice, true);
            lend(c, "c2", &alice, true);
            lend(c, "c1", &bob, true);
            assert!(crate::grants::end_loan(c, &loan.grant_id)?);
            assert_eq!(ids(visible_clients(c, &alice)?), vec!["c2"]);
            crate::db::delete_client(c, "c2")?;
            assert!(visible_clients(c, &alice)?.is_empty());
            c.execute("DELETE FROM users WHERE id = ?1", [&bob.id])?;
            let left: i64 = c.query_row("SELECT COUNT(*) FROM client_grants", [], |r| r.get(0))?;
            assert_eq!(left, 0);
            assert_eq!(ids(visible_clients(c, &carol)?), vec!["c1"]);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn owner_and_admin_come_before_a_stray_grant() {
        let (db, admin, carol, alice, _) = carol_and_friends();
        db.blocking(|c| {
            // The handler refuses these; the database alone can't.
            lend(c, "c1", &carol, false);
            lend(c, "c1", &admin, false);
            let as_carol = visible_client(c, &carol, "c1")?.unwrap();
            assert!(as_carol.grant.is_some());
            assert_eq!(client_access(&carol, &as_carol), Some(ClientAccess::Owner));
            let as_admin = visible_client(c, &admin, "c1")?.unwrap();
            assert_eq!(client_access(&admin, &as_admin), Some(ClientAccess::Admin));
            assert!(allows(client_access(&admin, &as_admin).unwrap(), ClientAction::Pool));
            assert!(visible_client(c, &alice, "c1")?.is_none());
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_loan_is_ended_by_the_owner_the_admin_or_its_borrower() {
        let (db, admin, carol, alice, bob) = carol_and_friends();
        db.blocking(|c| {
            let to_alice = lend(c, "c1", &alice, true);
            let to_bob = lend(c, "c1", &bob, true);
            let seen = |u: &User| visible_client(c, u, "c1").unwrap();
            assert!(may_end_loan(&carol, seen(&carol).as_ref(), &to_alice));
            assert!(may_end_loan(&admin, seen(&admin).as_ref(), &to_alice));
            assert!(may_end_loan(&alice, seen(&alice).as_ref(), &to_alice));
            assert!(
                !may_end_loan(&alice, seen(&alice).as_ref(), &to_bob),
                "not someone else's"
            );
            assert!(!may_end_loan(&carol, None, &to_alice));
            let c2 = visible_client(c, &carol, "c2")?;
            assert!(!may_end_loan(&carol, c2.as_ref(), &to_alice), "the loan's own client");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn a_pool_is_the_users_own_clients_and_every_client_for_the_admin() {
        let db = memory_db();
        let admin_id = add_user(&db, "admin", "admin");
        let alice_id = add_user(&db, "alice", "user");
        add_client(&db, "a1", &alice_id);
        add_client(&db, "z1", &admin_id);
        db.blocking(|c| {
            let pool = |clients: Vec<PlacementClient>, pooled: bool| {
                let mut ids: Vec<String> = clients
                    .into_iter()
                    .filter(|c| if pooled { c.can_pool } else { c.can_use })
                    .map(|c| c.client_id)
                    .collect();
                ids.sort();
                ids
            };
            let admins = placement_clients(c, &admin_id)?.unwrap();
            // The admin may send a job straight to Alice's client, and pool it.
            assert_eq!(pool(admins.clone(), false), vec!["a1", "z1"]);
            assert_eq!(pool(admins, true), vec!["a1", "z1"]);
            let alices = placement_clients(c, &alice_id)?.unwrap();
            assert_eq!(alices.len(), 1, "other people's clients aren't even listed");
            assert_eq!(pool(alices, true), vec!["a1"]);
            assert_eq!(placement_clients(c, "nobody")?, None);
            Ok(())
        })
        .unwrap();
    }
}
