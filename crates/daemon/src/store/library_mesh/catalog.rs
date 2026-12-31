//! Adapter to the flow library writer. Filesystem roots are local bindings and
//! never enter peer messages. The projection queue is consumed by that writer.
use super::*;
use std::path::Path;
use uuid::Uuid;

pub(super) fn bind(c: &Connection, scope: &Scope, root: &str) -> Result<()> {
    let path = Path::new(root);
    if !matches!(scope, Scope::Project(_))
        || !path.is_absolute()
        || !path.is_dir()
        || path.canonicalize().as_deref().ok() != Some(path)
    {
        return Err(Error::Invalid("expected a canonical project directory"));
    }
    let key = scope_key(scope)?;
    let local = format!("project:{root}");
    c.execute(
        "INSERT OR IGNORE INTO library_mesh_bindings VALUES(?,?)",
        (&key, &local),
    )?;
    if location(c, &key)? != local {
        return Err(Error::Conflict);
    }
    Ok(())
}

pub(super) fn location(c: &Connection, key: &str) -> Result<String> {
    if key == "user" {
        return Ok(key.into());
    }
    c.query_row(
        "SELECT local_scope FROM library_mesh_bindings WHERE scope=?",
        [key],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(Error::Invalid(
        "bind this project on the local machine first",
    ))
}

pub(super) fn index(c: &Connection, key: &str) -> Result<()> {
    let local = location(c, key)?;
    // Local authors can edit through the library SDK or import a Git working copy.
    // The journal cursor advances in the same transaction as each indexed batch.
    loop {
        let tx = c.unchecked_transaction()?;
        let after = tx
            .query_row(
                "SELECT sequence FROM library_mesh_watermarks WHERE scope=?",
                [key],
                |r| r.get::<_, u64>(0),
            )
            .optional()?
            .unwrap_or(0);
        let mut last = after;
        {
            let mut q=tx.prepare("SELECT seq,id,rev,parent,name,format,digest,length,deleted,tags FROM flow_revisions WHERE scope=? AND seq>? ORDER BY seq LIMIT ?")?;
            let mut rows = q.query((local.as_str(), after, PAGE))?;
            while let Some(row) = rows.next()? {
                last = row.get(0)?;
                let id: String = row.get(2)?;
                if known(&tx, key, &id)? {
                    continue;
                }
                let mut rev = Revision {
                    pattern: Uuid::parse_str(&row.get::<_, String>(1)?)
                        .map_err(|_| Error::Invalid("invalid catalog UUID"))?,
                    parents: row.get::<_, Option<String>>(3)?.into_iter().collect(),
                    name: row.get(4)?,
                    format: match row.get::<_, String>(5)?.as_str() {
                        "toml" => Format::Toml,
                        "json" => Format::Json,
                        _ => return Err(Error::Invalid("unknown source format")),
                    },
                    blob: row.get(6)?,
                    size: row.get(7)?,
                    deleted: row.get(8)?,
                    tags: serde_json::from_str(&row.get::<_, String>(9)?)
                        .map_err(|_| Error::Invalid("invalid catalog tags"))?,
                };
                // A library first shared after local collection may start at a
                // retained snapshot whose older parent is no longer available.
                if let Some(parent) = rev.parents.first()
                    && !known(&tx, key, parent)?
                {
                    if tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM flow_revisions WHERE scope=? AND rev=?)",
                        (&local, parent),
                        |r| r.get::<_, bool>(0),
                    )? {
                        return Err(Error::Invalid("catalog parent is out of order"));
                    }
                    rev.parents.clear();
                }
                if !revision_id(&id) || !rev.bounded() {
                    return Err(Error::Invalid("invalid catalog revision"));
                }
                // Only the revision's exact, typed source is eligible for replication.
                let source: Vec<u8> = tx.query_row(
                    "SELECT CAST(source AS BLOB) FROM flow_sources WHERE digest=? AND length=?",
                    (&rev.blob, rev.size),
                    |r| r.get(0),
                )?;
                if source.len() != rev.size as usize || digest(&source) != rev.blob {
                    return Err(Error::Invalid("invalid catalog content"));
                }
                parse_flow(rev.format, &source)?;
                let (rows,bytes):(usize,usize)=tx.query_row("SELECT (SELECT count(*) FROM library_revisions_mesh)+(SELECT count(*) FROM library_mesh_pending),
                    (SELECT coalesce(sum(size),0) FROM library_mesh_blobs)+(SELECT coalesce(sum(reserved),0) FROM library_mesh_pending)",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM library_mesh_blobs WHERE scope=? AND digest=?)",
                    (key, &rev.blob),
                    |r| r.get(0),
                )?;
                if rows >= MAX_REVISIONS || (!exists && bytes + rev.size as usize > MAX_BYTES) {
                    return Err(Error::Quota);
                }
                tx.execute(
                    "INSERT OR IGNORE INTO library_mesh_blobs VALUES(?,?,?)",
                    params![key, rev.blob, rev.size],
                )?;
                record(&tx, key, &id, &rev)?;
            }
        }
        if last == after {
            return Ok(());
        }
        tx.execute(
            "INSERT OR REPLACE INTO library_mesh_watermarks VALUES(?,?)",
            (key, last),
        )?;
        tx.commit()?;
    }
}

pub(super) fn publish(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
    id: &str,
    rev: &Revision,
) -> Result<()> {
    use super::super::library::{self, Details};
    use poimen_protocol::v2::library as local;

    let scope = location(tx, key)?;
    let pattern = Uuid::parse_str(&canonical_pattern(tx, key, rev.pattern)?)
        .map_err(|_| Error::Invalid("invalid pattern ID"))?;
    let revision = Uuid::parse_str(id).map_err(|_| Error::Invalid("invalid revision ID"))?;
    let previous = match library::find(tx, &scope, pattern, None) {
        Ok(entry) => Some(entry),
        Err("not_found") => None,
        Err(_) => return Err(Error::Invalid("cannot load library head")),
    };
    let parents = canonical_parents(tx, key, rev)?;
    let source:Vec<u8>=tx.query_row("SELECT CAST(source AS BLOB) FROM library_mesh_blobs b JOIN flow_sources s USING(digest) WHERE b.scope=? AND b.digest=?",(key,&rev.blob),|r|r.get(0))?;
    let flow = parse_flow(rev.format, &source)?;
    if previous
        .as_ref()
        .is_some_and(|e| !parents.contains(&e.revision.to_string()))
    {
        return Ok(()); // Review the divergent branch before changing the working copy.
    }
    if previous.is_none() {
        let mut q = tx.prepare(
            "SELECT id FROM library_revisions_mesh WHERE scope=? AND pattern=? AND head",
        )?;
        for head in q.query_map((key, pattern.to_string()), |r| r.get::<_, String>(0))? {
            if !parents.contains(&head?) {
                return Ok(());
            }
        }
    }
    let details = Details {
        schema: flow.version,
        roles: flow
            .nodes
            .iter()
            .map(|n| n.role.as_str())
            .collect::<Vec<_>>()
            .join(" "),
    };
    let mut entry = local::Entry {
        id: pattern,
        revision,
        parent: None,
        name: rev.name.clone(),
        digest: rev.blob.clone(),
        length: rev.size,
        tags: rev.tags.clone(),
        deleted: rev.deleted,
        sequence: 0,
        format: match rev.format {
            Format::Json => local::Format::Json,
            Format::Toml => local::Format::Toml,
        },
    };
    library::append(
        tx,
        &scope,
        previous.as_ref(),
        &mut entry,
        revision,
        &details,
    )
    .map_err(|code| match code {
        "name_conflict" => Error::Conflict,
        _ => Error::Invalid("cannot commit library revision"),
    })
}
