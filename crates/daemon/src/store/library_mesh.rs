//! The mesh journal lives in the daemon database. Only complete, validated snapshots
//! enter the revision graph. Staging survives restart and is private to its writer.
mod catalog;
pub(crate) mod dispatch;
use super::{Store, peers::valid_peer};
use poimen_domain::flow::Flow;
use poimen_protocol::library_mesh::*;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

#[derive(Debug)]
pub enum Error {
    Forbidden,
    Invalid(&'static str),
    Conflict,
    Quota,
    Storage(rusqlite::Error),
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Storage(e)
    }
}
type Result<T> = std::result::Result<T, Error>;

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn encode(rev: &Revision) -> String {
    serde_json::to_string(rev).expect("revision contains serializable fields")
}
fn decode(text: &str) -> Result<Revision> {
    serde_json::from_str(text).map_err(|_| Error::Invalid("invalid stored revision"))
}
fn scope_key(scope: &Scope) -> Result<String> {
    scope.key().map_err(Error::Invalid)
}

const AUTHOR: &str = "operator-edit";
const REPLICA: &str = "operator-replica";

impl Store {
    pub fn mesh_execution_node(
        &self,
        peer: &str,
        reference: &NodeRef,
    ) -> Result<poimen_domain::flow::Node> {
        self.mesh_execution_flow(peer, reference)?
            .nodes
            .into_iter()
            .find(|n| n.id == reference.node)
            .ok_or(Error::Forbidden)
    }
    pub(crate) fn mesh_execution_flow(
        &self,
        peer: &str,
        reference: &NodeRef,
    ) -> Result<poimen_domain::flow::Flow> {
        if !self.library_rights(peer, &reference.scope)?.execute {
            return Err(Error::Forbidden);
        }
        let key = scope_key(&reference.scope)?;
        catalog::index(&self.conn, &key)?;
        let rev = stored(&self.conn, &key, &reference.revision)?
            .filter(|r| !r.deleted)
            .ok_or(Error::Forbidden)?;
        let bytes:Vec<u8>=self.conn.query_row("SELECT CAST(source AS BLOB) FROM library_mesh_blobs b JOIN flow_sources s USING(digest) WHERE b.scope=? AND b.digest=?",(&key,&rev.blob),|r|r.get(0))?;
        parse_flow(rev.format, &bytes)
    }
    pub(crate) fn mesh_project_config(&self, scope: &Scope) -> Result<Option<std::path::PathBuf>> {
        let local = catalog::location(&self.conn, &scope_key(scope)?)?;
        Ok(local
            .strip_prefix("project:")
            .map(|p| std::path::Path::new(p).join(".poimen/config.toml")))
    }

    fn configure_mesh_limits(&self, scope: &Scope, key: &str) -> Result<()> {
        let project = self.mesh_project_config(scope)?;
        let root = poimen_config::config_root(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )
        .map_err(|_| Error::Invalid("invalid configuration root"))?;
        let uid = crate::current_uid().map_err(|_| Error::Forbidden)?;
        let config = poimen_config::load(&root, project.as_deref(), uid)
            .map_err(|_| Error::Invalid("invalid library configuration"))?;
        self.library_configure(&catalog::location(&self.conn, key)?, config.config.flow)
            .map_err(|_| Error::Invalid("cannot configure library quota"))
    }

    pub fn mesh_bind(&self, scope: &Scope, root: &str) -> Result<()> {
        catalog::bind(&self.conn, scope, root)
    }
    pub fn library_grant(&self, peer: &str, scope: &Scope, rights: Rights) -> Result<()> {
        if !valid_peer(peer) {
            return Err(Error::Invalid("invalid peer"));
        }
        let key = scope_key(scope)?;
        let tx = self.conn.unchecked_transaction()?;
        if rights == Rights::default() {
            tx.execute(
                "DELETE FROM library_permissions WHERE peer=? AND scope=?",
                (peer, &key),
            )?;
        } else {
            tx.execute(
                "INSERT OR REPLACE INTO library_permissions VALUES (?,?,?,?,?,?)",
                params![
                    peer,
                    key,
                    rights.read,
                    rights.write,
                    rights.execute,
                    rights.remote_account
                ],
            )?;
        }
        if !rights.write {
            tx.execute(
                "DELETE FROM library_mesh_pending WHERE principal=? AND scope=?",
                (peer, &key),
            )?;
        }
        tx.execute("UPDATE peer_epoch SET epoch=epoch+1", [])?;
        tx.commit()?;
        Ok(())
    }

    pub fn library_rights(&self, peer: &str, scope: &Scope) -> Result<Rights> {
        Ok(self.conn.query_row("SELECT can_read,can_write,can_execute,remote_account FROM library_permissions WHERE peer=? AND scope=?",
            (peer, scope_key(scope)?), |r| Ok(Rights { read:r.get(0)?, write:r.get(1)?, execute:r.get(2)?, remote_account:r.get(3)? })).optional()?.unwrap_or_default())
    }

    pub fn library_cache(&self, peer: &str, scope: &Scope, status: Option<&str>) -> Result<String> {
        let key = scope_key(scope)?;
        if let Some(status) = status {
            self.conn.execute(
                "INSERT OR REPLACE INTO library_mesh_cache VALUES (?,?,?)",
                (peer, &key, status),
            )?;
        }
        Ok(self
            .conn
            .query_row(
                "SELECT status FROM library_mesh_cache WHERE peer=? AND scope=?",
                (peer, &key),
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or_else(|| "unknown".into()))
    }

    /// The caller holds the daemon store mutex from authorization through the page,
    /// chunk or transaction. The authenticated machine ID comes from the door.
    pub fn library_serve(&self, peer: &str, req: PeerRequest) -> Result<Answer> {
        if !valid_peer(peer) {
            return Err(Error::Forbidden);
        }
        match req {
            PeerRequest::Discover { after } => self.discover(Some(peer), &after),
            PeerRequest::Transfer { scope, action } => {
                let rights = self.library_rights(peer, &scope)?;
                let allowed = match action {
                    Transfer::Metadata { .. } | Transfer::Page { .. } | Transfer::Chunk { .. } => {
                        rights.read
                    }
                    Transfer::Offer { .. } | Transfer::Append { .. } => rights.write,
                };
                if !allowed {
                    return Err(Error::Forbidden);
                }
                self.transfer(peer, &scope, action)
            }
        }
    }

    pub fn library_local(&self, req: PeerRequest) -> Result<Answer> {
        match req {
            PeerRequest::Discover { after } => self.discover(None, &after),
            PeerRequest::Transfer { scope, action } => self.transfer(REPLICA, &scope, action),
        }
    }

    pub(crate) fn mesh_review(&self, scope: &Scope, left: &str, right: &str) -> Result<Answer> {
        let key = scope_key(scope)?;
        catalog::index(&self.conn, &key)?;
        let head = |id: &str| -> Result<(String, Entry)> {
            let canonical = canonical_revision(&self.conn, &key, id)?;
            let pattern = self
                .conn
                .query_row(
                    "SELECT pattern FROM library_revisions_mesh WHERE scope=? AND id=? AND head",
                    (&key, &canonical),
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .ok_or(Error::Conflict)?;
            let revision = stored(&self.conn, &key, id)?.ok_or(Error::Conflict)?;
            Ok((
                pattern,
                Entry {
                    id: canonical,
                    revision,
                    head: true,
                },
            ))
        };
        let (a, left) = head(left)?;
        let (b, right) = head(right)?;
        if a != b || left.id == right.id {
            return Err(Error::Conflict);
        }
        Ok(Answer::Review {
            left: Box::new(left),
            right: Box::new(right),
        })
    }

    pub fn mesh_edit(&self, scope: &Scope, action: Transfer) -> Result<Answer> {
        self.transfer(AUTHOR, scope, action)
    }

    fn discover(&self, peer: Option<&str>, after: &str) -> Result<Answer> {
        if !after.is_empty() {
            Scope::parse(after).map_err(Error::Invalid)?;
        }
        let mut q = self.conn.prepare(if peer.is_some() {
            "SELECT scope FROM library_permissions WHERE peer=?1 AND can_read AND scope>?2 ORDER BY scope LIMIT ?3"
        } else {
            "SELECT DISTINCT scope FROM library_revisions_mesh WHERE ?1 IS NULL AND scope>?2 ORDER BY scope LIMIT ?3"
        })?;
        let keys = q.query_map(params![peer, after, PAGE], |r| r.get::<_, String>(0))?;
        let scopes = keys
            .map(|row| Scope::parse(&row?).map_err(Error::Invalid))
            .collect::<Result<_>>()?;
        Ok(Answer::Libraries { scopes })
    }

    fn transfer(&self, principal: &str, scope: &Scope, action: Transfer) -> Result<Answer> {
        let key = scope_key(scope)?;
        if matches!(action, Transfer::Offer { .. } | Transfer::Append { .. }) {
            self.configure_mesh_limits(scope, &key)?;
        }
        catalog::index(&self.conn, &key)?;
        match action {
            Transfer::Page { after, heads_only } => {
                let mut q = self.conn.prepare("SELECT seq,id,manifest,head FROM library_revisions_mesh WHERE scope=? AND seq>? AND (NOT ? OR head) ORDER BY seq LIMIT ?")?;
                let mut rows = q.query(params![key, after, heads_only, PAGE + 1])?;
                let mut entries = Vec::new();
                let mut last = 0;
                while let Some(row) = rows.next()? {
                    if entries.len() == PAGE {
                        return Ok(Answer::Page {
                            entries,
                            next: Some(last),
                        });
                    }
                    last = row.get(0)?;
                    entries.push(Entry {
                        id: row.get(1)?,
                        revision: decode(&row.get::<_, String>(2)?)?,
                        head: row.get(3)?,
                    });
                }
                Ok(Answer::Page {
                    entries,
                    next: None,
                })
            }
            Transfer::Metadata { id } => {
                let revision =
                    stored(&self.conn, &key, &id)?.ok_or(Error::Invalid("revision unavailable"))?;
                let head = self.conn.query_row(
                    "SELECT head FROM library_revisions_mesh WHERE scope=? AND id=?",
                    (&key, canonical_revision(&self.conn, &key, &id)?),
                    |r| r.get(0),
                )?;
                Ok(Answer::Metadata {
                    entry: Entry { id, revision, head },
                })
            }
            Transfer::Chunk { id, offset } => {
                if !revision_id(&id) {
                    return Err(Error::Invalid("invalid revision id"));
                }
                // Never serve a blob by digest alone. Its revision must belong to this scope.
                let data = self.conn.query_row("SELECT substr(CAST(s.source AS BLOB),?3+1,?4) FROM library_revisions_mesh r JOIN flow_sources s ON s.digest=json_extract(r.manifest,'$.blob') WHERE r.scope=?1 AND r.id=?2 AND ?3 < s.length",
                    params![key,canonical_revision(&self.conn,&key,&id)?,offset,CHUNK], |r| r.get::<_,Vec<u8>>(0)).optional()?.ok_or(Error::Invalid("revision or offset unavailable"))?;
                Ok(Answer::Chunk {
                    offset,
                    data: ArtifactChunk::encode(&data),
                })
            }
            Transfer::Offer { id, revision } => self.offer(principal, &key, &id, &revision),
            Transfer::Append { id, offset, data } => {
                self.append(principal, &key, &id, offset, &data)
            }
        }
    }

    fn offer(&self, who: &str, key: &str, id: &str, rev: &Revision) -> Result<Answer> {
        if !rev.bounded() || !revision_id(id) {
            return Err(Error::Invalid("invalid revision metadata or digest"));
        }
        let tx = self.conn.unchecked_transaction()?;
        if let Some(previous) = stored(&tx, key, id)? {
            if previous != *rev {
                return Err(Error::Invalid("revision identity mismatch"));
            }
            return Ok(Answer::Receipt { offset: None });
        }
        if who != AUTHOR {
            let mut missing = Vec::new();
            for parent in &rev.parents {
                if parent == id {
                    return Err(Error::Invalid("revision cannot parent itself"));
                }
                if !known(&tx, key, parent)? {
                    missing.push(parent.clone());
                }
            }
            if !missing.is_empty() {
                return Ok(Answer::Parents { missing });
            }
        }
        if who != AUTHOR && alias_equivalent(&tx, key, id, rev)? {
            tx.commit()?;
            return Ok(Answer::Receipt { offset: None });
        }
        check_parents(&tx, key, rev, who == AUTHOR)?;
        if let Some((offset,pending)) = tx.query_row("SELECT length(content),manifest FROM library_mesh_pending WHERE principal=? AND scope=? AND id=?", (who,key,id), |r|Ok((r.get(0)?,r.get::<_,String>(1)?))).optional()? {
            if decode(&pending)?!=*rev {return Err(Error::Invalid("conflicting offer"));}
            return Ok(Answer::Receipt {offset:Some(offset)});
        }
        // Count reserved bytes as well as committed bytes before accepting an offer.
        let (rows,bytes):(usize,usize) = tx.query_row("SELECT (SELECT count(*) FROM library_revisions_mesh)+(SELECT count(*) FROM library_mesh_pending), (SELECT coalesce(sum(size),0) FROM library_mesh_blobs)+(SELECT coalesce(sum(reserved),0) FROM library_mesh_pending)",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
        if rows >= MAX_REVISIONS {
            return Err(Error::Quota);
        }
        let existing = tx
            .query_row(
                "SELECT size FROM library_mesh_blobs WHERE scope=? AND digest=?",
                (key, &rev.blob),
                |r| r.get::<_, u32>(0),
            )
            .optional()?;
        if existing.is_some_and(|size| size != rev.size) {
            return Err(Error::Invalid("blob length mismatch"));
        }
        let offset = if existing.is_some() {
            commit_revision(&tx, key, id, rev)?;
            None
        } else {
            let local = catalog::location(&tx, key)?;
            let limit = tx
                .query_row(
                    "SELECT max_bytes FROM flow_limits WHERE scope=?",
                    [&local],
                    |r| r.get::<_, usize>(0),
                )
                .optional()?
                .unwrap_or(MAX_BYTES);
            let charged = super::library::charged(&tx, &local)
                .map_err(|_| Error::Invalid("cannot measure library storage"))?
                as usize;
            if bytes + rev.size as usize > MAX_BYTES || charged + rev.size as usize > limit {
                return Err(Error::Quota);
            }
            tx.execute(
                "INSERT INTO library_mesh_pending VALUES(?,?,?,?,?,X'')",
                params![who, key, id, encode(rev), rev.size],
            )?;
            Some(0)
        };
        tx.commit()?;
        Ok(Answer::Receipt { offset })
    }

    fn append(&self, who: &str, key: &str, id: &str, offset: u32, data: &str) -> Result<Answer> {
        if !revision_id(id) || data.len() > CHUNK.div_ceil(3) * 4 {
            return Err(Error::Invalid("invalid chunk"));
        }
        let bytes = ArtifactChunk::decode(data)
            .filter(|b| !b.is_empty() && b.len() <= CHUNK)
            .ok_or(Error::Invalid("invalid chunk"))?;
        let tx = self.conn.unchecked_transaction()?;
        if known(&tx, key, id)? {
            return Ok(Answer::Receipt { offset: None });
        }
        let (manifest,mut content):(String,Vec<u8>)=tx.query_row("SELECT manifest,content FROM library_mesh_pending WHERE principal=? AND scope=? AND id=?", (who,key,id),|r|Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or(Error::Invalid("offer revision first"))?;
        let rev = decode(&manifest)?;
        if bytes.len() != CHUNK.min(rev.size.saturating_sub(offset) as usize) {
            return Err(Error::Invalid("invalid chunk length"));
        }
        let end = offset as usize + bytes.len();
        if end > rev.size as usize || offset as usize > content.len() {
            return Err(Error::Invalid("chunk outside revision"));
        }
        if (offset as usize) < content.len() {
            if content.get(offset as usize..end) != Some(&bytes) {
                return Err(Error::Invalid("conflicting retry"));
            }
            return Ok(Answer::Receipt {
                offset: Some(content.len() as u32),
            });
        }
        content.extend_from_slice(&bytes);
        let next = if content.len() == rev.size as usize {
            tx.execute(
                "DELETE FROM library_mesh_pending WHERE principal=? AND scope=? AND id=?",
                (who, key, id),
            )?;
            if rev.blob != digest(&content) || parse_flow(rev.format, &content).is_err() {
                tx.commit()?;
                return Err(Error::Invalid("corrupt or invalid flow"));
            }
            let local = catalog::location(&tx, key)?;
            let limit: u64 = tx.query_row(
                "SELECT max_bytes FROM flow_limits WHERE scope=?",
                [&local],
                |r| r.get(0),
            )?;
            let used = super::library::charged(&tx, &local)
                .map_err(|_| Error::Invalid("cannot measure library storage"))?;
            if used.saturating_add(u64::from(rev.size)) > limit {
                tx.commit()?;
                return Err(Error::Quota);
            }
            if let Err(error) = check_parents(&tx, key, &rev, who == AUTHOR) {
                tx.commit()?;
                return Err(error);
            }
            tx.execute(
                "INSERT OR IGNORE INTO flow_sources(digest,source,length) VALUES(?,?,?)",
                params![
                    rev.blob,
                    std::str::from_utf8(&content).map_err(|_| Error::Invalid("invalid UTF-8"))?,
                    rev.size
                ],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO library_mesh_blobs VALUES(?,?,?)",
                params![key, rev.blob, rev.size],
            )?;
            commit_revision(&tx, key, id, &rev)?;
            None
        } else {
            tx.execute("UPDATE library_mesh_pending SET content=?4 WHERE principal=?1 AND scope=?2 AND id=?3",params![who,key,id,content])?;
            Some(content.len() as u32)
        };
        tx.commit()?;
        Ok(Answer::Receipt { offset: next })
    }
}

fn parse_flow(format: Format, bytes: &[u8]) -> Result<Flow> {
    let result = match format {
        Format::Toml => poimen_config::patterns::parse_toml(
            std::str::from_utf8(bytes).map_err(|_| Error::Invalid("invalid UTF-8"))?,
        ),
        Format::Json => Flow::from_json(bytes),
    };
    result.map_err(|_| Error::Invalid("invalid flow"))
}
fn canonical_revision(c: &Connection, key: &str, id: &str) -> Result<String> {
    Ok(c.query_row(
        "SELECT canonical FROM library_mesh_aliases WHERE scope=? AND alias=?",
        (key, id),
        |r| r.get(0),
    )
    .optional()?
    .unwrap_or_else(|| id.into()))
}
fn canonical_pattern(c: &Connection, key: &str, pattern: uuid::Uuid) -> Result<String> {
    let id = pattern.to_string();
    Ok(c.query_row(
        "SELECT canonical FROM library_mesh_patterns WHERE scope=? AND alias=?",
        (key, &id),
        |r| r.get(0),
    )
    .optional()?
    .unwrap_or(id))
}
fn canonical_parents(c: &Connection, key: &str, rev: &Revision) -> Result<Vec<String>> {
    let mut parents = rev
        .parents
        .iter()
        .map(|p| canonical_revision(c, key, p))
        .collect::<Result<Vec<_>>>()?;
    parents.sort();
    Ok(parents)
}

fn alias_equivalent(c: &Connection, key: &str, id: &str, rev: &Revision) -> Result<bool> {
    let parents = canonical_parents(c, key, rev)?;
    let pattern = canonical_pattern(c, key, rev.pattern)?;
    let mut candidates=c.prepare("SELECT id,manifest,pattern FROM library_revisions_mesh WHERE scope=?1 AND json_extract(manifest,'$.name')=?2 AND json_extract(manifest,'$.blob')=?3 AND (pattern=?4 OR ?5)")?;
    let mut rows = candidates.query(params![
        key,
        rev.name,
        rev.blob,
        pattern,
        parents.is_empty()
    ])?;
    while let Some(row) = rows.next()? {
        let other = decode(&row.get::<_, String>(1)?)?;
        if other.name != rev.name
            || other.tags != rev.tags
            || other.format != rev.format
            || other.deleted != rev.deleted
            || other.size != rev.size
            || canonical_parents(c, key, &other)? != parents
        {
            continue;
        }
        let canonical: String = row.get(0)?;
        let object: String = row.get(2)?;
        // A name can be reused after deletion. Only coalesce independent roots
        // when the local pattern is live and the incoming identity is new.
        if pattern!=object && (!parents.is_empty() || !c.query_row("SELECT EXISTS(SELECT 1 FROM library_revisions_mesh WHERE scope=?1 AND pattern=?2 AND head AND NOT json_extract(manifest,'$.deleted')) AND NOT EXISTS(SELECT 1 FROM library_revisions_mesh WHERE scope=?1 AND pattern=?3)",(key,&object,&pattern),|r|r.get::<_,bool>(0))?) {continue;}
        let count: usize = c.query_row("SELECT count(*) FROM library_mesh_aliases", [], |r| {
            r.get(0)
        })?;
        if count >= MAX_REVISIONS {
            return Err(Error::Quota);
        }
        if pattern != object {
            c.execute(
                "INSERT INTO library_mesh_patterns VALUES(?,?,?)",
                (key, rev.pattern.to_string(), object),
            )?;
        }
        c.execute(
            "INSERT INTO library_mesh_aliases VALUES(?,?,?,?)",
            (key, id, canonical, encode(rev)),
        )?;
        return Ok(true);
    }
    Ok(false)
}
fn stored(c: &Connection, key: &str, id: &str) -> Result<Option<Revision>> {
    c.query_row("SELECT manifest FROM library_revisions_mesh WHERE scope=?1 AND id=?2 UNION ALL SELECT manifest FROM library_mesh_aliases WHERE scope=?1 AND alias=?2",(key,id),|r|r.get::<_,String>(0)).optional()?.map(|s|decode(&s)).transpose()
}

fn known(c: &Connection, key: &str, id: &str) -> Result<bool> {
    Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM library_revisions_mesh WHERE scope=?1 AND id=?2 UNION ALL SELECT 1 FROM library_mesh_aliases WHERE scope=?1 AND alias=?2)",(key,id),|r|r.get(0))?)
}

fn check_parents(c: &Connection, key: &str, rev: &Revision, editing: bool) -> Result<()> {
    let pattern = canonical_pattern(c, key, rev.pattern)?;
    let parents = canonical_parents(c, key, rev)?;
    if parents.windows(2).any(|p| p[0] == p[1]) {
        return Err(Error::Invalid("merge parents identify the same revision"));
    }
    for parent in parents {
        let head = c
            .query_row(
                "SELECT head FROM library_revisions_mesh WHERE scope=? AND pattern=? AND id=?",
                (key, &pattern, parent),
                |r| r.get::<_, bool>(0),
            )
            .optional()?
            .ok_or(Error::Invalid("missing parent in pattern"))?;
        if editing && !head {
            return Err(Error::Conflict);
        }
    }
    if rev.parents.is_empty()
        && c.query_row(
            "SELECT EXISTS(SELECT 1 FROM library_revisions_mesh WHERE scope=? AND pattern=?)",
            (key, &pattern),
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(Error::Conflict);
    }
    Ok(())
}

fn commit_revision(
    c: &rusqlite::Transaction<'_>,
    key: &str,
    id: &str,
    rev: &Revision,
) -> Result<()> {
    catalog::publish(c, key, id, rev)?;
    record(c, key, id, rev)
}

fn record(c: &Connection, key: &str, id: &str, rev: &Revision) -> Result<()> {
    c.execute(
        "INSERT INTO library_revisions_mesh(scope,id,pattern,head,manifest) VALUES(?,?,?,1,?)",
        (
            key,
            id,
            canonical_pattern(c, key, rev.pattern)?,
            encode(rev),
        ),
    )?;
    for parent in canonical_parents(c, key, rev)? {
        c.execute(
            "UPDATE library_revisions_mesh SET head=0 WHERE scope=? AND id=?",
            (key, parent),
        )?;
    }
    // Other transfers of the same immutable ID are complete as well.
    c.execute(
        "DELETE FROM library_mesh_pending WHERE scope=? AND id=?",
        (key, id),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;

pub(super) fn retired_file(
    c: &Connection,
    scope: &str,
    name: &str,
    format: &str,
    digest: &str,
) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM library_revisions_mesh tomb
    JOIN library_revisions_mesh old ON old.scope=tomb.scope AND old.pattern=tomb.pattern
    WHERE tomb.scope=coalesce((SELECT scope FROM library_mesh_bindings WHERE local_scope=?1),
                              CASE WHEN ?1='user' THEN 'user' END)
      AND tomb.head AND json_extract(tomb.manifest,'$.deleted')
      AND json_extract(old.manifest,'$.name')=?2
      AND json_extract(old.manifest,'$.format')=?3
      AND json_extract(old.manifest,'$.blob')=?4)",
        params![scope, name, format, digest],
        |r| r.get(0),
    )
}

/// Seal shared history before the primary collector advances its retention floor.
/// Reconnecting devices always request the current heads, including tombstones.
pub(super) fn before_collection(c: &Connection, local: &str) -> Result<()> {
    let scope = if local == "user" {
        let shared:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM library_permissions WHERE scope='user' UNION ALL SELECT 1 FROM library_mesh_watermarks WHERE scope='user')",[],|r|r.get(0))?;
        shared.then(|| "user".to_owned())
    } else {
        c.query_row(
            "SELECT scope FROM library_mesh_bindings WHERE local_scope=?",
            [local],
            |r| r.get(0),
        )
        .optional()?
    };
    if let Some(key) = scope {
        catalog::index(c, &key)?;
    }
    Ok(())
}
