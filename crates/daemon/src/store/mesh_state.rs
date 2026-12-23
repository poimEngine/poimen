//! The network this machine belongs to, as one JSON document (#241). The document is the
//! authority's state or a member's registry; its signed lists are checked again on every load, so
//! a damaged or edited file cannot make the daemon trust a list the authority never signed.
use super::{Store, db_err};
use rusqlite::{OptionalExtension, params};
use std::io;

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS mesh_network (
        id INTEGER PRIMARY KEY CHECK(id=1), state TEXT NOT NULL
    );
";

impl Store {
    pub fn mesh_network(&self) -> io::Result<Option<String>> {
        self.conn
            .query_row("SELECT state FROM mesh_network WHERE id=1", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(db_err)
    }

    pub fn set_mesh_network(&self, state: &str) -> io::Result<()> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO mesh_network VALUES(1, ?1)",
                params![state],
            )
            .map(|_| ())
            .map_err(db_err)
    }
}
