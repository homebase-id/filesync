//! Local observations: what each folder holds on disk.

use super::*;

impl ReadTx<'_> {
    // ---- local observations ----

    /// The id of the local row at `path`; for the root, the root's id (it has no row). Walks
    /// down from the nearest folder found before in this transaction, and keeps the folders it
    /// finds.
    /// The id and kind of the row named `name` (of sibling hash `key`) in the folder `parent`
    /// (an id), by the unique index.
    fn local_child(&self, parent: i64, name: &str, key: i32) -> Result<Option<(i64, i64)>> {
        Ok(self
            .prep(
                "SELECT id, kind FROM local \
                 WHERE folder = $F AND parent = ?1 AND name_key = ?2 AND name = ?3",
            )?
            .query_row(params![parent, key, name], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?)
    }

    pub(super) fn local_id_at(&self, path: &RelPath) -> Result<Option<i64>> {
        let full = path.as_str();
        // The longest known prefix: the whole path, a folder above it, or the root.
        let mut known = full.len();
        let mut id = loop {
            if known == 0 {
                match self.key(NodeId::ROOT)? {
                    Some(root) => break root,
                    None => return Ok(None),
                }
            }
            if let Some(&id) = self.local_ids.borrow().get(&full[..known]) {
                break id;
            }
            known = full[..known].rfind('/').unwrap_or(0);
        };
        if known == full.len() {
            return Ok(Some(id));
        }
        let mut stmt = self.prep(
            "SELECT id, kind FROM local \
                 WHERE folder = $F AND parent = ?1 AND name_key = ?2 AND name = ?3",
        )?;
        let mut at = if known == 0 { 0 } else { known + 1 };
        for name in full[at..].split('/') {
            let found: Option<(i64, i64)> = stmt
                .query_row(params![id, sibling_hash(name), name], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?;
            let Some((child, kind)) = found else {
                return Ok(None);
            };
            id = child;
            at += name.len();
            if kind == codec::kind_to(NodeKind::Folder) {
                self.local_ids
                    .borrow_mut()
                    .insert(full[..at].to_owned(), id);
            }
            at += 1;
        }
        Ok(Some(id))
    }

    /// Forgets the folders [`ReadTx::local_id_at`] and [`ReadTx::folder_path`] found: called after
    /// (not before: its own lookups would find the old places again) any write that moves,
    /// removes or rekeys a folder's row.
    pub(super) fn forget_local_ids(&self) {
        self.local_ids.borrow_mut().clear();
        self.local_paths.borrow_mut().clear();
    }

    /// The id of the folder at `path`, to write a row into: the root's id is assigned on first
    /// use.
    pub(super) fn folder_id_for_write(&self, path: &RelPath) -> Result<Option<i64>> {
        if path.is_root() {
            return self.key_or_insert(NodeId::ROOT).map(Some);
        }
        self.local_id_at(path)
    }

    /// The path of the folder `id` (the root's id gives the root), walking up its parents
    /// until a folder found before in this transaction; every folder on the way is kept.
    pub(super) fn folder_path(&self, id: i64) -> Result<RelPath> {
        // Borrowed only around lookups and inserts, never across a query.
        if let Some(p) = self.local_paths.borrow().get(&id) {
            return Ok(p.clone());
        }
        if self.local_paths.borrow().is_empty()
            && let Some(root) = self.key(NodeId::ROOT)?
        {
            self.local_paths.borrow_mut().insert(root, RelPath::root());
        }
        let mut stmt = self.prep("SELECT parent, name FROM local WHERE folder = $F AND id = ?1")?;
        let mut chain: Vec<(i64, String)> = Vec::new();
        let mut at = id;
        let mut path = loop {
            if let Some(p) = self.local_paths.borrow().get(&at) {
                break p.clone();
            }
            if chain.len() >= MAX_DEPTH {
                return Err(StateError::Corrupt(format!(
                    "local row {id}: parent chain too deep, or a cycle"
                )));
            }
            let (parent, name): (i64, String) = stmt
                .query_row([at], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?
                .ok_or_else(|| {
                    StateError::Corrupt(format!("local row {id} is not connected to the root"))
                })?;
            chain.push((at, name));
            at = parent;
        };
        let mut cache = self.local_paths.borrow_mut();
        for (folder, name) in chain.into_iter().rev() {
            path = path
                .join(&name)
                .map_err(|e| StateError::Corrupt(format!("local name {name:?}: {e}")))?;
            cache.insert(folder, path.clone());
        }
        Ok(path)
    }

    pub(super) fn raw_local(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<RawLocal>> {
        let mut stmt = self.prep(sql)?;
        let rows = stmt.query_map(params, |r| RawLocal::read(r, 0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Rows found without their path: each path is its folder's (derived once per folder)
    /// plus its name.
    pub(super) fn with_paths(&self, raw: Vec<RawLocal>) -> Result<Vec<LocalRow>> {
        raw.into_iter()
            .map(|r| {
                let known = self
                    .local_paths
                    .borrow()
                    .get(&r.parent)
                    .map(|p| p.join(&r.name));
                let path = match known {
                    Some(path) => path,
                    None => self.folder_path(r.parent)?.join(&r.name),
                }
                .map_err(|e| StateError::Corrupt(format!("local name {:?}: {e}", r.name)))?;
                r.into_row(path)
            })
            .collect()
    }

    /// The folder `node` is in locally: the root for a top-level item, `None` without a row.
    pub fn local_parent(&self, node: NodeId) -> Result<Option<NodeId>> {
        let parent: Option<Vec<u8>> = self
            .prep(
                "SELECT p.uuid FROM local l JOIN nodes n ON n.id = l.id \
                 JOIN nodes p ON p.id = l.parent WHERE n.uuid = ?1 AND l.folder = $F",
            )?
            .query_row([node.0.as_bytes()], |r| r.get(0))
            .optional()?;
        parent.as_deref().map(codec::node).transpose()
    }

    pub fn get_local(&self, path: &RelPath) -> Result<Option<LocalRow>> {
        let (Some(parent), Some(name)) = (path.parent(), path.name()) else {
            return Ok(None);
        };
        let Some(parent) = self.local_id_at(&parent)? else {
            return Ok(None);
        };
        let raw = self.raw_local(
            &format!(
                "SELECT {LOCAL_COLS} {LOCAL_FROM} \
                 WHERE l.parent = ?1 AND l.name_key = ?2 AND l.name = ?3"
            ),
            params![parent, sibling_hash(name), name],
        )?;
        raw.into_iter()
            .next()
            .map(|r| r.into_row(path.clone()))
            .transpose()
    }

    pub fn local_by_node(&self, node: NodeId) -> Result<Option<LocalRow>> {
        let raw = self.raw_local(
            &format!("SELECT {LOCAL_COLS} {LOCAL_FROM} WHERE n.uuid = ?1"),
            [node.0.as_bytes()],
        )?;
        Ok(self.with_paths(raw)?.into_iter().next())
    }

    /// The node of the folder at `path`: the root for the empty path, `None` if no row is
    /// recorded there.
    pub fn local_node_at(&self, path: &RelPath) -> Result<Option<NodeId>> {
        if path.is_root() {
            return Ok(Some(NodeId::ROOT));
        }
        self.local_id_at(path)?
            .map(|id| self.uuid_of(id))
            .transpose()
    }

    /// Whether a row holds `id` ([`ReadTx::local_by_file_id`] without the rows).
    pub fn holds_file_id(&self, id: &FileId) -> Result<bool> {
        let (lo, hi) = codec::file_id_parts(id);
        let held = self
            .prep(
                "SELECT 1 FROM local WHERE folder = $F AND file_id = ?1 AND file_id_hi IS ?2 \
                 AND volume = ?3 LIMIT 1",
            )?
            .query_row(params![lo, hi, id.volume as i64], |_| Ok(()))
            .optional()?;
        Ok(held.is_some())
    }

    pub fn local_by_file_id(&self, id: &FileId) -> Result<Vec<LocalRow>> {
        self.local_by_file(id, Some(id.volume))
    }

    /// [`ReadTx::local_by_file_id`] whatever the volume's number: for an item of the folder's
    /// own volume, whose number may be another after a restart (on Unix), while a file's id
    /// on it stays.
    pub fn local_by_file_on_any_volume(&self, id: &FileId) -> Result<Vec<LocalRow>> {
        self.local_by_file(id, None)
    }

    /// The rows with `id`'s file part, on `volume` or on any.
    fn local_by_file(&self, id: &FileId, volume: Option<u64>) -> Result<Vec<LocalRow>> {
        let (lo, hi) = codec::file_id_parts(id);
        let raw = self.raw_local(
            &format!(
                "SELECT {LOCAL_COLS} {LOCAL_FROM} \
                 WHERE l.file_id = ?1 AND l.file_id_hi IS ?2 AND (?3 IS NULL OR l.volume = ?3)"
            ),
            params![lo, hi, volume.map(|v| v as i64)],
        )?;
        self.with_paths(raw)
    }

    /// The nodes of the local subtree at `path` (its top included) that this folder has a base
    /// of, or the drive holds (the mirror), each with whether it has a base: one query. A
    /// subtree too deep (or a cycle) is corrupt, as for [`ReadTx::local_subtree`].
    pub fn held_below(&self, path: &RelPath) -> Result<Vec<(NodeId, bool)>> {
        let Some(start) = self.local_id_at(path)? else {
            return Ok(Vec::new());
        };
        let mut stmt = self.prep(
            "WITH RECURSIVE sub(id, depth) AS ( \
                 VALUES (?1, 0) \
                 UNION ALL \
                 SELECT l.id, sub.depth + 1 FROM local l JOIN sub ON l.parent = sub.id \
                 WHERE l.folder = $F AND sub.depth < ?2) \
             SELECT n.uuid, EXISTS (SELECT 1 FROM base b WHERE b.folder = $F AND b.id = sub.id), \
                 sub.depth \
             FROM sub JOIN nodes n ON n.id = sub.id \
             WHERE sub.depth >= ?2 \
                OR EXISTS (SELECT 1 FROM base b WHERE b.folder = $F AND b.id = sub.id) \
                OR EXISTS (SELECT 1 FROM remote m WHERE m.id = sub.id)",
        )?;
        let rows = stmt.query_map(params![start, MAX_DEPTH as i64], |r| {
            Ok((
                r.get::<_, Vec<u8>>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        rows.map(|r| {
            let (uuid, base, depth) = r?;
            if depth as usize >= MAX_DEPTH {
                return Err(StateError::Corrupt(format!(
                    "below {path}: too deep, or a cycle"
                )));
            }
            Ok((codec::node(&uuid)?, base))
        })
        .collect()
    }

    /// `path` and everything below it with their ids, unsorted.
    pub(super) fn subtree_raw(&self, path: &RelPath) -> Result<Vec<(RelPath, RawLocal)>> {
        let Some(start) = self.local_id_at(path)? else {
            return Ok(Vec::new());
        };
        let mut stmt = self.prep(&format!(
            "WITH RECURSIVE sub(id, path, depth) AS ( \
                 VALUES (?1, ?2, 0) \
                 UNION ALL \
                 SELECT l.id, CASE WHEN sub.path = '' THEN l.name ELSE sub.path || '/' || l.name END, \
                 sub.depth + 1 \
                 FROM local l JOIN sub ON l.parent = sub.id \
                 WHERE l.folder = $F AND sub.depth < ?3) \
             SELECT {LOCAL_COLS}, sub.path, sub.depth FROM sub \
             JOIN local l ON l.folder = $F AND l.id = sub.id JOIN nodes n ON n.id = l.id"
        ))?;
        let rows = stmt.query_map(params![start, path.as_str(), MAX_DEPTH as i64], |r| {
            Ok((
                r.get::<_, String>(LOCAL_COL_COUNT)?,
                r.get::<_, i64>(LOCAL_COL_COUNT + 1)?,
                RawLocal::read(r, 0)?,
            ))
        })?;
        rows.map(|r| {
            let (p, depth, raw) = r?;
            if depth as usize >= MAX_DEPTH {
                return Err(StateError::Corrupt(format!(
                    "below {path}: too deep, or a cycle"
                )));
            }
            Ok((codec::rel_path(&p)?, raw))
        })
        .collect()
    }

    /// `path` and everything below it, in walk order.
    pub fn local_subtree(&self, path: &RelPath) -> Result<Vec<LocalRow>> {
        let mut rows = self
            .subtree_raw(path)?
            .into_iter()
            .map(|(p, raw)| raw.into_row(p))
            .collect::<Result<Vec<_>>>()?;
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(rows)
    }

    /// Of `nodes`, the files here left to be hashed on send ([`LocalRow::send_hash`]): a query
    /// per [`PENDING_CHUNK`](super::dirty::PENDING_CHUNK) nodes, none for none.
    pub fn sending_among(&self, nodes: &[NodeId]) -> Result<Vec<NodeId>> {
        use super::dirty::PENDING_CHUNK;
        let mut sending = Vec::new();
        if nodes.is_empty() {
            return Ok(sending);
        }
        static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            let rows = vec!["(?)"; PENDING_CHUNK].join(", ");
            format!(
                "WITH q(u) AS (VALUES {rows}) SELECT DISTINCT q.u FROM q \
                 CROSS JOIN nodes n ON n.uuid = q.u \
                 JOIN local l ON l.id = n.id AND l.folder = $F WHERE l.send_hash = 1"
            )
        });
        let mut stmt = self.prep(&SQL)?;
        for chunk in nodes.chunks(PENDING_CHUNK) {
            let pad = std::iter::repeat_n(&chunk[0], PENDING_CHUNK - chunk.len());
            let params = chunk.iter().chain(pad).map(|n| n.0.as_bytes().to_vec());
            let rows = stmt.query_map(rusqlite::params_from_iter(params), |r| {
                r.get::<_, Vec<u8>>(0)
            })?;
            for row in rows {
                sending.push(codec::node(&row?)?);
            }
        }
        Ok(sending)
    }

    /// The files here not hashed yet (being written, locked, unreadable; their own index):
    /// what they are in waits for them (sync semantics §6.3).
    pub fn unhashed_files(&self) -> Result<Vec<NodeId>> {
        let mut stmt = self.prep(
            "SELECT n.uuid FROM local l JOIN nodes n ON n.id = l.id \
             WHERE l.folder = $F AND l.hash IS NULL AND l.kind = 0 AND l.send_hash = 0",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, Vec<u8>>(0))?;
        rows.map(|r| codec::node(&r?)).collect()
    }

    /// The direct children of the folder at `parent` (the root for an empty path), in walk
    /// order.
    pub fn local_children(&self, parent: &RelPath) -> Result<Vec<LocalRow>> {
        match self.local_id_at(parent)? {
            Some(id) => self.children_of(id, parent),
            None => Ok(Vec::new()),
        }
    }

    /// The direct children of `folder` (a row read in this transaction), in walk order.
    pub fn local_children_of(&self, folder: &LocalRow) -> Result<Vec<LocalRow>> {
        match self.key(folder.node)? {
            Some(id) => self.children_of(id, &folder.path),
            None => Ok(Vec::new()),
        }
    }

    /// The children of the folder at `parent` whose name has sibling hash `key`, as
    /// [`ReadTx::base_named`]: the local spelling's (the same as its remote name's).
    pub fn local_named(&self, parent: &RelPath, key: i32) -> Result<Vec<LocalRow>> {
        let Some(id) = self.local_id_at(parent)? else {
            return Ok(Vec::new());
        };
        let raw = self.raw_local(
            &format!("SELECT {LOCAL_COLS} {LOCAL_FROM} WHERE l.parent = ?1 AND l.name_key = ?2"),
            params![id, key],
        )?;
        rows_below(parent, raw)
    }

    pub(super) fn children_of(&self, id: i64, path: &RelPath) -> Result<Vec<LocalRow>> {
        let raw = self.raw_local(
            &format!("SELECT {LOCAL_COLS} {LOCAL_FROM} WHERE l.parent = ?1"),
            [id],
        )?;
        rows_below(path, raw)
    }

    pub fn local_count(&self) -> Result<u64> {
        self.count("SELECT COUNT(*) FROM local WHERE folder = $F")
    }
}

/// Rows of the folder at `path`, in walk order.
fn rows_below(path: &RelPath, raw: Vec<RawLocal>) -> Result<Vec<LocalRow>> {
    let mut rows = raw
        .into_iter()
        .map(|r| {
            let child = path
                .join(&r.name)
                .map_err(|e| StateError::Corrupt(format!("local name {:?}: {e}", r.name)))?;
            r.into_row(child)
        })
        .collect::<Result<Vec<_>>>()?;
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(rows)
}

/// A local row as stored, before its path is known.
pub(super) struct RawLocal {
    id: i64,
    uuid: Vec<u8>,
    kind: i64,
    size: i64,
    mtime_ns: i64,
    ctime_ns: i64,
    volume: i64,
    file_id: i64,
    file_id_hi: Option<i64>,
    executable: Option<bool>,
    hash: Option<Vec<u8>>,
    parent: i64,
    name: String,
    tags: Option<String>,
    send_hash: bool,
}

impl RawLocal {
    /// Reads [`LOCAL_COLS`] starting at column `at`.
    pub(super) fn read(r: &Row<'_>, at: usize) -> rusqlite::Result<Self> {
        Ok(RawLocal {
            id: r.get(at)?,
            uuid: r.get(at + 1)?,
            kind: r.get(at + 2)?,
            size: r.get(at + 3)?,
            mtime_ns: r.get(at + 4)?,
            ctime_ns: r.get(at + 5)?,
            volume: r.get(at + 6)?,
            file_id: r.get(at + 7)?,
            file_id_hi: r.get(at + 8)?,
            executable: r.get(at + 9)?,
            hash: r.get(at + 10)?,
            parent: r.get(at + 11)?,
            name: r.get(at + 12)?,
            tags: r.get(at + 13)?,
            send_hash: r.get(at + 14)?,
        })
    }

    pub(super) fn into_row(self, path: RelPath) -> Result<LocalRow> {
        Ok(LocalRow {
            path,
            node: codec::node(&self.uuid)?,
            kind: codec::kind_from(self.kind)?,
            fingerprint: codec::fingerprint_from(
                self.size,
                self.mtime_ns,
                self.ctime_ns,
                self.volume,
                self.file_id,
                self.file_id_hi,
            ),
            executable: self.executable,
            hash: self.hash.as_deref().map(codec::hash_from).transpose()?,
            tags: self.tags.as_deref().map(tags_from_str),
            send_hash: self.send_hash,
        })
    }
}

impl FolderTx<'_> {
    /// Inserts or updates the row of `row.node` at `row.path`. Fails with
    /// [`StateError::Conflict`] if the node is recorded at another path (move it, or delete
    /// that row, first), if another node holds the path, or if the parent folder has no row.
    pub fn put_local(&self, row: &LocalRow) -> Result<()> {
        let (Some(parent_path), Some(name)) = (row.path.parent(), row.path.name()) else {
            return Err(StateError::Conflict("the root has no row".into()));
        };
        let parent = self.folder_id_for_write(&parent_path)?.ok_or_else(|| {
            StateError::Conflict(format!("{} has no recorded parent folder", row.path))
        })?;
        let (id, new) = self.node_key(row.node)?;
        let key = sibling_hash(name);
        // A node new to the DB has no row yet.
        let place: Option<(i64, String, i64)> = if new {
            None
        } else {
            self.prep("SELECT parent, name, kind FROM local WHERE folder = $F AND id = ?1")?
                .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?
        };
        let was_folder = match place {
            Some((p, n, _)) if p != parent || n != name => {
                let at = self.local_by_node(row.node)?.map(|r| r.path);
                return Err(StateError::Conflict(format!(
                    "{:?} is already at {at:?}",
                    row.node
                )));
            }
            // At its own place: nobody else holds it.
            Some((_, _, kind)) => kind == codec::kind_to(NodeKind::Folder),
            None => {
                if self.local_child(parent, name, key)?.is_some() {
                    return Err(StateError::Conflict(format!("{} is taken", row.path)));
                }
                false
            }
        };
        let fp = &row.fingerprint;
        let (lo, hi) = codec::file_id_parts(&fp.file_id);
        self.prep(
            "INSERT INTO local (folder, id, parent, name, kind, size, mtime_ns, ctime_ns, \
                 volume, file_id, file_id_hi, executable, hash, tags, name_key, send_hash) \
                 VALUES ($F, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15) \
                 ON CONFLICT (id, folder) DO UPDATE SET kind = ?4, size = ?5, \
                 mtime_ns = ?6, ctime_ns = ?7, volume = ?8, file_id = ?9, file_id_hi = ?10, \
                 executable = ?11, hash = ?12, tags = ?13, send_hash = ?15",
        )?
        .execute(params![
            id,
            parent,
            name,
            codec::kind_to(row.kind),
            fp.size as i64,
            fp.mtime_ns,
            fp.ctime_ns,
            fp.file_id.volume as i64,
            lo,
            hi,
            row.executable,
            row.hash.as_ref().map(codec::hash_to),
            row.tags.as_ref().map(tags_to_string),
            key,
            // Only a file not hashed yet is hashed on send.
            row.send_hash && row.hash.is_none() && row.kind == NodeKind::File,
        ])?;
        // The row didn't move (checked above): what was found stays right, unless a folder
        // became a file. A new folder is known from now on.
        if was_folder && row.kind != NodeKind::Folder {
            self.forget_local_ids();
        } else if row.kind == NodeKind::Folder {
            self.local_ids
                .borrow_mut()
                .insert(row.path.as_str().to_owned(), id);
        }
        Ok(())
    }

    /// Deletes the row of `node`. A folder's contents must go first (or use
    /// [`FolderTx::delete_local_subtree`]): rows below a deleted folder would have no path.
    pub fn delete_local(&self, node: NodeId) -> Result<bool> {
        let Some(id) = self.key(node)? else {
            return Ok(false);
        };
        let has_children = self
            .prep("SELECT 1 FROM local WHERE folder = $F AND parent = ?1 LIMIT 1")?
            .query_row([id], |_| Ok(()))
            .optional()?
            .is_some();
        if has_children {
            return Err(StateError::Conflict(format!(
                "{node:?} still has rows below it"
            )));
        }
        let kind: Option<i64> = self
            .prep("DELETE FROM local WHERE folder = $F AND id = ?1 RETURNING kind")?
            .query_row([id], |r| r.get(0))
            .optional()?;
        if kind == Some(codec::kind_to(NodeKind::Folder)) {
            self.forget_local_ids();
        }
        Ok(kind.is_some())
    }

    /// The upload of `node`'s file, hashed on send while it showed `seen`, sent bytes of
    /// content `hash`: its row takes that hash if it still shows `seen`, and is hashed on send
    /// no more. Whether it took it: else it stays to be hashed, not free any more (it has a
    /// base), so it is read before it is planned again.
    pub fn sent_hash(&self, node: NodeId, seen: &Fingerprint, hash: ContentHash) -> Result<bool> {
        let Some(row) = self.local_by_node(node)?.filter(|r| r.send_hash) else {
            return Ok(true);
        };
        if row.fingerprint != *seen {
            return Ok(false);
        }
        self.prep(
            "UPDATE local SET hash = ?2, send_hash = 0 \
             WHERE folder = $F AND id = (SELECT id FROM nodes WHERE uuid = ?1)",
        )?
        .execute(params![node.0.as_bytes(), codec::hash_to(&hash)])?;
        Ok(true)
    }

    /// `node`'s file can't be read as it is sent: a file not hashed yet from now on, which
    /// waits as such (sync semantics §6.3), no more hashed on send.
    pub fn unsend(&self, node: NodeId) -> Result<()> {
        self.prep(
            "UPDATE local SET send_hash = 0 \
             WHERE folder = $F AND id = (SELECT id FROM nodes WHERE uuid = ?1)",
        )?
        .execute([node.0.as_bytes()])?;
        Ok(())
    }

    /// The item recorded for `old` is node `new` from now on (adoption): same place, same
    /// observation, and its contents stay inside it.
    pub fn rekey_local(&self, old: NodeId, new: NodeId) -> Result<()> {
        let old_id = self
            .key(old)?
            .ok_or_else(|| StateError::Conflict(format!("{old:?} has no row")))?;
        let new_id = self.key_or_insert(new)?;
        let kind: Option<i64> = self
            .prep("UPDATE local SET id = ?2 WHERE folder = $F AND id = ?1 RETURNING kind")?
            .query_row([old_id, new_id], |r| r.get(0))
            .optional()?;
        if kind == Some(codec::kind_to(NodeKind::Folder)) {
            self.prep("UPDATE local SET parent = ?2 WHERE folder = $F AND parent = ?1")?
                .execute([old_id, new_id])?;
            self.forget_local_ids();
        }
        Ok(())
    }

    /// Moves the row at `from`, and with it everything below, to `to` (a folder was moved or
    /// renamed): one row changes. Fails if `to` is taken or its folder has no row.
    pub fn move_local_subtree(&self, from: &RelPath, to: &RelPath) -> Result<()> {
        let conflict = || StateError::Conflict(format!("can't move {from} to {to}"));
        if from.is_root() || to.starts_with(from) {
            return Err(conflict());
        }
        let (Some(to_parent), Some(name)) = (to.parent(), to.name()) else {
            return Err(conflict());
        };
        let id = self.local_id_at(from)?.ok_or_else(conflict)?;
        let parent = self.folder_id_for_write(&to_parent)?.ok_or_else(conflict)?;
        if self.local_id_at(to)?.is_some() {
            return Err(conflict());
        }
        self.prep(
            "UPDATE local SET parent = ?2, name = ?3, name_key = ?4 WHERE folder = $F AND id = ?1",
        )?
        .execute(params![id, parent, name, sibling_hash(name)])?;
        self.forget_local_ids();
        Ok(())
    }

    /// Deletes the rows of `path` and everything below it and returns them.
    pub fn delete_local_subtree(&self, path: &RelPath) -> Result<Vec<LocalRow>> {
        let raw = self.subtree_raw(path)?;
        let mut stmt = self.prep("DELETE FROM local WHERE folder = $F AND id = ?1")?;
        for (_, r) in &raw {
            stmt.execute([r.id])?;
        }
        if raw
            .iter()
            .any(|(_, r)| r.kind == codec::kind_to(NodeKind::Folder))
        {
            self.forget_local_ids();
        }
        let mut rows = raw
            .into_iter()
            .map(|(p, r)| r.into_row(p))
            .collect::<Result<Vec<_>>>()?;
        rows.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(rows)
    }
}
