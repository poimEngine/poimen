//! Metadata used for Studio ordering and search, shared by identical immutable sources.
use super::*;

pub(super) fn index_source(
    db_conn: &Connection,
    digest: &str,
    format: Format,
    flow: &poimen_domain::flow::Flow,
) -> Result<()> {
    db(db_conn.execute(
        "INSERT OR IGNORE INTO flow_gallery_sources VALUES (?,?,?,?)",
        params![
            digest,
            format.extension(),
            flow.is_event_driven(),
            flow.summary.as_deref().unwrap_or("")
        ],
    ))?;
    Ok(())
}

impl Store {
    pub(crate) fn library_gallery(
        &self,
        scope: &str,
        query: &str,
        offset: u32,
        anchor: Option<&str>,
    ) -> Result<Answer> {
        if query.len() > 256 {
            return Err("invalid_request");
        }
        // Heads created before this index (or received from peers) need one backfill.
        let mut missing = db(self.conn.prepare(
            "SELECT DISTINCT r.digest,r.format FROM flow_heads h JOIN flow_revisions r ON r.rev=h.rev
             WHERE h.scope=? AND h.deleted=0 AND NOT EXISTS
             (SELECT 1 FROM flow_gallery_sources g WHERE g.digest=r.digest AND g.format=r.format)"
        ))?;
        let keys = db(db(missing.query_map([scope], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }))?
        .collect::<rusqlite::Result<Vec<_>>>())?;
        for (digest, format) in keys {
            let source: String = db(self.conn.query_row(
                "SELECT source FROM flow_sources WHERE digest=?",
                [&digest],
                |r| r.get(0),
            ))?;
            let (format, flow) = match format.as_str() {
                "json" => (
                    Format::Json,
                    poimen_config::patterns::parse_json(source.as_bytes()),
                ),
                "toml" => (Format::Toml, poimen_config::patterns::parse_toml(&source)),
                _ => return Err("storage_error"),
            };
            index_source(
                &self.conn,
                &digest,
                format,
                &flow.map_err(|_| "invalid_graph")?,
            )?;
        }

        let from = "FROM flow_heads h JOIN flow_revisions r ON r.rev=h.rev
            JOIN flow_gallery_sources g ON g.digest=r.digest AND g.format=r.format
            WHERE h.scope=?1 AND h.deleted=0 AND (?2='' OR
            instr(lower(r.name||' '||r.roles||' '||r.tags||' '||g.summary),lower(?2))>0)";
        let position = if let Some(name) = anchor {
            let kind: Option<bool> = db(self
                .conn
                .query_row(
                    &format!("SELECT g.event_driven {from} AND h.name=?3"),
                    params![scope, query, name],
                    |r| r.get(0),
                )
                .optional())?;
            kind.map(|kind| {
                db(self.conn.query_row(
                    &format!(
                        "SELECT count(*) {from} AND
                (g.event_driven>?3 OR (g.event_driven=?3 AND h.name<?4))"
                    ),
                    params![scope, query, kind, name],
                    |r| r.get(0),
                ))
            })
            .transpose()?
        } else {
            None
        };
        let total =
            db(self
                .conn
                .query_row(&format!("SELECT count(*) {from}"), (scope, query), |r| {
                    r.get(0)
                }))?;
        let mut stmt = db(self.conn.prepare(&format!(
            "SELECT {COLUMNS},g.event_driven {from}
            ORDER BY g.event_driven DESC,h.name LIMIT ?3 OFFSET ?4"
        )))?;
        let rows = db(db(
            stmt.query_map(params![scope, query, MAX_PAGE, offset], |r| {
                Ok(poimen_protocol::v2::library::GalleryEntry {
                    entry: row(r)?,
                    event_driven: r.get(10)?,
                })
            }),
        )?
        .collect::<rusqlite::Result<Vec<_>>>())?;
        Ok(Answer::Gallery {
            rows,
            total,
            position,
            snapshot: self.library_latest(scope)?,
        })
    }
}
