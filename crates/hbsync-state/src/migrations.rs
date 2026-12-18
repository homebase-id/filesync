//! The state DB's schema. `PRAGMA user_version` holds its version: a new DB is made at
//! [`VERSION`] by [`SCHEMA`]; one of version [`BASE`] or later is brought up to it by
//! [`MIGRATIONS`], each adding one. A DB older than `BASE` (before 0.7) isn't upgraded: its
//! account is set up again.
//!
//! Changing the schema:
//! - a migration is appended, and [`SCHEMA`] makes the same change: a new DB never runs
//!   migrations. `the_schema_is_what_an_upgrade_makes` checks that they agree;
//! - a migration's data steps (filling a column, a kv row) are for the DBs it upgrades: what a
//!   new DB needs too goes in [`SCHEMA`] or in creating it ([`apply`]);
//! - migrations are append-only once released: never edit one that has shipped;
//! - a release that ships a [`SCHEMA`] the first time freezes its schema, as SQLite keeps it, in
//!   `v<N>.sql` beside `v13.sql`, for the test to bring up to date too.

use std::collections::BTreeSet;

use rusqlite::{Connection, TransactionBehavior};

use crate::{Result, StateError};

/// The oldest version upgraded: 0.7.0's and 0.7.1's.
const BASE: u32 = 13;

/// The whole schema, as of [`VERSION`]: one DB per account. The drive's side (`nodes`, `remote`,
/// `removed`, `kv`) is the account's; each synced folder has its rows in the other tables,
/// with `folder` last in every key and index: a node's rows are found by id, a folder's listings
/// by parent or file id, and a folder alone matches no index, so the planner (which has no
/// statistics) never scans a whole folder for a lookup. The exceptions: `local_unhashed`,
/// partial, holds a folder's files not hashed yet alone, and only a query with its condition
/// reads it; `dirty` is keyed by folder first, as a folder reads its own marks in pages and
/// counts them every sync (keyed by node, each read passed every other folder's), and its
/// lookups of a node or a subtree name the folder too (`CROSS JOIN` where the planner would
/// otherwise read the folder's whole dirty set). `base_parent` ends with a row's kind, after
/// its folder: the count of a folder's base files reads that index alone, and a folder alone
/// still matches none.
const SCHEMA: &str = r#"
    -- Every node gets a small integer id once; every other table is keyed by it, so the
    -- 16-byte UUID is stored a single time. AUTOINCREMENT: an id is never handed out again,
    -- even after its node is forgotten.
    CREATE TABLE nodes (
        id   INTEGER PRIMARY KEY AUTOINCREMENT,
        uuid BLOB NOT NULL UNIQUE
    );

    -- The folders this account syncs on this device. `top` is the drive's node a folder
    -- holds (the drive's root for the main folder); its rows below are in its own coordinates,
    -- its top being the root. `marker` matches the marker file in the folder's `.hbsync`.
    CREATE TABLE folders (
        id       INTEGER PRIMARY KEY AUTOINCREMENT,
        top      BLOB NOT NULL UNIQUE,
        path     TEXT NOT NULL,
        marker   TEXT NOT NULL,
        added_at INTEGER NOT NULL,                    -- Unix seconds
        kind     INTEGER NOT NULL DEFAULT 1           -- 0 main, 1 role, 2 Desktop
    );

    -- Per folder: the last state both sides agreed on (the three-way merge's ancestor).
    CREATE TABLE base (
        folder         INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id             INTEGER NOT NULL,              -- nodes.id
        parent         INTEGER NOT NULL,              -- nodes.id
        name           TEXT NOT NULL,                 -- remote spelling
        kind           INTEGER NOT NULL,              -- 0 file, 1 folder
        hash           BLOB,                          -- remote hash: algorithm byte + 32 bytes
        size           INTEGER,
        mtime_ms       INTEGER,
        executable     INTEGER NOT NULL DEFAULT 0,
        remote_file_id BLOB NOT NULL,                 -- finds the node of a tombstone
        version_tag    BLOB NOT NULL,                 -- the version agreed on (conflict ids)
        content_state  INTEGER NOT NULL DEFAULT 0,    -- 0 local, 1 pinned, 2 online-only, 3 wanted
        local_name     TEXT,                          -- recorded local spelling, if any
        local_hash     BLOB,                          -- hash of the local bytes then
        tags           TEXT,                          -- Finder tags (JSON, node schema `tags`); NULL: none
        name_key       INTEGER NOT NULL DEFAULT 0,    -- sibling hash of name (below)
        PRIMARY KEY (id, folder),
        UNIQUE (remote_file_id, folder)
    ) WITHOUT ROWID;
    -- Each side's rows by their name's sibling hash (`hbsync_namemap::sibling_hash`) with their
    -- folder: planning a change reads the rows that may clash with its name, not the whole
    -- folder. The base's with each row's kind, so a folder's base files are counted from the
    -- index alone (`ReadTx::base_file_count`).
    CREATE INDEX base_parent ON base(parent, name_key, folder, kind);

    -- Per folder: what the last observation saw on disk, as a tree: each row holds its folder
    -- and its on-disk name, so a path is derived and a moved folder changes one row.
    CREATE TABLE local (
        folder     INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id         INTEGER NOT NULL,                  -- nodes.id
        parent     INTEGER NOT NULL,                  -- nodes.id of the folder (the root's id at the top)
        name       TEXT NOT NULL,                     -- local spelling
        kind       INTEGER NOT NULL,
        size       INTEGER NOT NULL,
        mtime_ns   INTEGER NOT NULL,
        ctime_ns   INTEGER NOT NULL,
        volume     INTEGER NOT NULL,                  -- part of the fingerprint: a root that moves
                                                      -- to another volume rehashes
        file_id    INTEGER NOT NULL,                  -- low 64 bits
        file_id_hi INTEGER,                           -- high 64 bits, only when not zero
        executable INTEGER,                           -- NULL where the OS has no x bit
        hash       BLOB,                              -- NULL until hashed (files)
        tags       TEXT,                              -- Finder tags (JSON); NULL: not known (none on
                                                      -- this system, or the read failed)
        name_key   INTEGER NOT NULL DEFAULT 0,        -- sibling hash of name
        send_hash  INTEGER NOT NULL DEFAULT 0,        -- 1: a new file hashed as it is sent (hash
                                                      -- NULL by design; sync semantics §3)
        PRIMARY KEY (id, folder),
        -- A name once in a folder; and the rows that may clash with a name, by its sibling
        -- hash (one index for both: a row in costs one page fewer than two would). name_key
        -- is always sibling_hash(name), as on every side (the narrow views rely on it too).
        UNIQUE (parent, name_key, name, folder)
    ) WITHOUT ROWID;
    CREATE INDEX local_file_id ON local(file_id, folder);
    -- The files not hashed yet (being written, locked, unreadable): every plan holds what they
    -- are in (sync semantics §6.3). Few, and only they in it: not the files hashed on send,
    -- which may be all of a first sync's.
    CREATE INDEX local_unhashed ON local(folder) WHERE hash IS NULL AND kind = 0 AND send_hash = 0;

    -- The client's copy of the live remote nodes (the remote side of the merge), the drive's
    -- whole tree.
    CREATE TABLE remote (
        id            INTEGER PRIMARY KEY,            -- nodes.id
        file_id       BLOB NOT NULL UNIQUE,
        version_tag   BLOB NOT NULL,
        parent        INTEGER NOT NULL,               -- nodes.id
        kind          INTEGER NOT NULL,
        name          TEXT NOT NULL,
        hash          BLOB,                           -- files only
        size          INTEGER,
        mtime_ms      INTEGER,
        executable    INTEGER NOT NULL DEFAULT 0,
        content_extra TEXT,                           -- unknown content keys (JSON), kept on rewrite
        token         BLOB,                           -- what the remote needs to write the file
                                                      -- again without reading it; NULL: not known
        changed_at    INTEGER,                        -- the server's time of the version; NULL for
                                                      -- this device's own write until the feed
                                                      -- brings it where it matters
        name_key      INTEGER NOT NULL DEFAULT 0,     -- sibling hash of name
        writable      INTEGER NOT NULL DEFAULT 0      -- another identity's drive: its share
                                                      -- gives this one Write on the node
    );
    CREATE INDEX remote_parent ON remote(parent, name_key);

    -- Per folder: nodes whose local or remote side changed and still need reconciling.
    CREATE TABLE dirty (
        folder INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id     INTEGER NOT NULL,
        seq    INTEGER NOT NULL DEFAULT 0,            -- its mark's version, moved on by a change
                                                      -- of the drive's picture: a round clears
                                                      -- only the one it read
        PRIMARY KEY (folder, id)
    ) WITHOUT ROWID;

    -- Per folder: items parked under a temporary name in their folder, with the name they had.
    CREATE TABLE parked (
        folder        INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id            INTEGER NOT NULL,
        original_name TEXT NOT NULL,
        PRIMARY KEY (id, folder)
    ) WITHOUT ROWID;

    -- Per folder: conflict-copy forks in progress (written before the rename, in the same
    -- folder), so a crash in between can be completed instead of misread.
    CREATE TABLE forks (
        folder   INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id       INTEGER NOT NULL,
        new_node INTEGER NOT NULL,
        to_name  TEXT NOT NULL,
        PRIMARY KEY (id, folder)
    ) WITHOUT ROWID;

    -- Node ids that lost a reference since the last collection (see AccountTx::collect_nodes).
    -- Not unique: a trigger's conflict handling yields to the statement that fired it, and a
    -- repeated id costs nothing (the table is emptied at each collection).
    CREATE TABLE gone (id INTEGER NOT NULL);
    CREATE TRIGGER local_gone AFTER DELETE ON local
        BEGIN INSERT INTO gone VALUES (old.id), (old.parent); END;
    CREATE TRIGGER local_regone AFTER UPDATE OF id, parent ON local
        WHEN old.id IS NOT new.id OR old.parent IS NOT new.parent
        BEGIN INSERT INTO gone VALUES (old.id), (old.parent); END;
    CREATE TRIGGER base_gone AFTER DELETE ON base
        BEGIN INSERT INTO gone VALUES (old.id), (old.parent); END;
    CREATE TRIGGER base_regone AFTER UPDATE OF parent ON base
        WHEN old.parent IS NOT new.parent
        BEGIN INSERT INTO gone VALUES (old.parent); END;
    CREATE TRIGGER remote_gone AFTER DELETE ON remote
        BEGIN INSERT INTO gone VALUES (old.id), (old.parent); END;
    CREATE TRIGGER remote_regone AFTER UPDATE OF parent ON remote
        WHEN old.parent IS NOT new.parent
        BEGIN INSERT INTO gone VALUES (old.parent); END;
    CREATE TRIGGER dirty_gone AFTER DELETE ON dirty
        BEGIN INSERT INTO gone VALUES (old.id); END;
    CREATE TRIGGER parked_gone AFTER DELETE ON parked
        BEGIN INSERT INTO gone VALUES (old.id); END;
    CREATE TRIGGER forks_gone AFTER DELETE ON forks
        BEGIN INSERT INTO gone VALUES (old.id), (old.new_node); END;

    -- The account's cursors and settings (the feed's cursor, the identity).
    CREATE TABLE kv (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL) WITHOUT ROWID;

    -- Per folder: cursors and settings (the journal's cursor, the filter's fingerprint).
    CREATE TABLE folder_kv (
        folder INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        key    TEXT NOT NULL,
        value  TEXT NOT NULL,
        PRIMARY KEY (folder, key)
    ) WITHOUT ROWID;

    -- Per folder: what was synced, for people to see (the writer keeps the newest few hundred).
    CREATE TABLE synced (
        id     INTEGER PRIMARY KEY AUTOINCREMENT,
        folder INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        at     INTEGER NOT NULL,                      -- Unix seconds
        kind   INTEGER NOT NULL,
        path   TEXT NOT NULL,
        files  INTEGER NOT NULL,
        bytes  INTEGER NOT NULL
    );
    CREATE INDEX synced_folder ON synced(folder, id);

    -- Per folder: downloads about to be put in place (written before a batch of them runs),
    -- each with the base its commit writes: one whose commit a crash lost is still known as its
    -- node, as of that version.
    CREATE TABLE placing (
        folder         INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id             INTEGER NOT NULL,              -- nodes.id
        path           TEXT NOT NULL,                 -- where it goes
        parent         INTEGER NOT NULL,              -- nodes.id; the rest as in base
        name           TEXT NOT NULL,
        kind           INTEGER NOT NULL,
        hash           BLOB,
        size           INTEGER,
        mtime_ms       INTEGER,
        executable     INTEGER NOT NULL DEFAULT 0,
        remote_file_id BLOB NOT NULL,
        version_tag    BLOB NOT NULL,
        tags           TEXT,
        placed_tags    TEXT,                          -- what the item holds of tags; NULL: not known
        prior_tags     TEXT,                          -- what it held before; NULL: not known
        base_at        BLOB,                          -- the base's version its plan saw (empty: no
                                                      -- base; NULL: a record not checked)
        held_ms        INTEGER,                       -- since when recovery found its file there
                                                      -- but not hashed yet; NULL: not so far
        PRIMARY KEY (id, folder)
    ) WITHOUT ROWID;
    CREATE TRIGGER placing_gone AFTER DELETE ON placing
        BEGIN INSERT INTO gone VALUES (old.id), (old.parent); END;

    -- Per folder: operations the drive refused for good (a request it won't take as it is),
    -- not sent again while what they would send is the same, for an hour at most, and until
    -- Sync now (sync semantics §8a). Read whole before each plan: few rows, if any.
    CREATE TABLE refused (
        folder  INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id      INTEGER NOT NULL,                     -- nodes.id
        op      TEXT NOT NULL,                        -- the operation's kind
        key     TEXT NOT NULL,                        -- what it sends or fetches, as the engine
                                                      -- keys it: another is another operation
        refused INTEGER NOT NULL,                     -- 0: one strike (a download whose bytes
                                                      -- didn't match once), 1: refused
        why     TEXT NOT NULL,
        at      INTEGER NOT NULL,                     -- Unix ms
        PRIMARY KEY (id, folder, op)
    ) WITHOUT ROWID;
    CREATE TRIGGER refused_gone AFTER DELETE ON refused
        BEGIN INSERT INTO gone VALUES (old.id); END;

    -- Recently deleted: the removed remote nodes (node schema, archivalStatus 2), restorable
    -- until purged. By UUID, not nodes.id: these nodes are out of the tree and its collection.
    CREATE TABLE removed (
        node          BLOB PRIMARY KEY,
        file_id       BLOB NOT NULL UNIQUE,
        version_tag   BLOB NOT NULL,
        parent        BLOB NOT NULL,
        kind          INTEGER NOT NULL,
        name          TEXT NOT NULL,
        hash          BLOB,                           -- files only
        size          INTEGER,
        mtime_ms      INTEGER,
        executable    INTEGER NOT NULL DEFAULT 0,
        content_extra TEXT,                           -- as in remote, without rm
        removed_at    INTEGER,                        -- Unix ms; NULL: open (this device's own
                                                      -- removal, until the feed brings its time)
        token         BLOB,                           -- as in remote
        seq           INTEGER NOT NULL DEFAULT 0      -- its place in this device's order of
                                                      -- recording removals (kv `deleted.seq`):
                                                      -- emptying as listed takes the rows up to
                                                      -- the counter the listing read; no index
    ) WITHOUT ROWID;
    CREATE INDEX removed_at ON removed(removed_at);
    CREATE INDEX removed_parent ON removed(parent);
    -- The removed folders alone: what the guard asks of them at each sync with work
    -- (`ReadTx::taken_files`) is read here, not from every row of Recently deleted.
    CREATE INDEX removed_folders ON removed(node, removed_at) WHERE kind = 1;

    -- File ids deleted for good (a tombstone, or an announced hard delete taken): Homebase never
    -- gives one back, so no row may put one back in the mirror or Recently deleted. With the
    -- tombstone it left while that is still on the drive (its version and time, the server's:
    -- deleted hard once old enough), and since when it is known gone (the server's time; NULL:
    -- not known yet, the next purge's). No index: the daily purge reads them all once.
    CREATE TABLE gone_files (
        file_id     BLOB PRIMARY KEY,
        version_tag BLOB,
        at          INTEGER,
        gone_at     INTEGER
    ) WITHOUT ROWID;

    -- Files the identity said once aren't there (its own 404), at the version this device knew
    -- then: gone for good only when it says so again, a minute on at least, at that version
    -- (sync semantics §8b). Any row of the file, or an answer that it is there, clears it.
    -- Few rows, if any.
    CREATE TABLE gone_suspects (
        file_id     BLOB PRIMARY KEY,
        version_tag BLOB,                             -- the version this device knew; NULL: none
        at          INTEGER NOT NULL                  -- Unix ms, this device's clock
    ) WITHOUT ROWID;

    -- Rows of the drive this client can't read as nodes (a version that doesn't decrypt,
    -- changes a node's kind, a newer writer's), there all the same: a folder that is one keeps
    -- what is in it from being an orphan, and a node whose newer version is one is held (its
    -- writes fork). Any later row of the file, or its delete, clears it. Few rows, if any.
    CREATE TABLE unreadable (
        file_id     BLOB PRIMARY KEY,
        version_tag BLOB NOT NULL,                    -- the version that didn't read
        node        BLOB,                             -- its uniqueId and groupId, where they read
        parent      BLOB
    ) WITHOUT ROWID;

    -- Per folder: nodes of deletes the mass-delete guard holds for the user (sync semantics
    -- §7), out of the dirty set until answered: not planned again every sync. Back in it, all
    -- of them, when a plan's view reaches one, on an answer, and at each engine's first sync.
    -- No trigger into `gone`: a node leaves only back into the dirty set (or with its folder,
    -- its base going too).
    CREATE TABLE held_deletes (
        folder INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id     INTEGER NOT NULL,
        PRIMARY KEY (id, folder)
    ) WITHOUT ROWID;
"#;

/// Migrations after [`BASE`]: the first takes a DB from `BASE` to `BASE + 1`.
const MIGRATIONS: &[&str] = &[
    // 14: each row's sibling hash (`hbsync_namemap::sibling_hash` of its name, which `apply`
    // gives SQL as `sibling_hash`), indexed with its folder on every side: planning a change
    // reads the rows that may clash with its name, not the whole folder.
    "ALTER TABLE base ADD COLUMN name_key INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE local ADD COLUMN name_key INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE remote ADD COLUMN name_key INTEGER NOT NULL DEFAULT 0;
    UPDATE base SET name_key = sibling_hash(name);
    UPDATE local SET name_key = sibling_hash(name);
    UPDATE remote SET name_key = sibling_hash(name);
    DROP INDEX base_parent;
    CREATE INDEX base_parent ON base(parent, name_key, folder);
    DROP INDEX remote_parent;
    CREATE INDEX remote_parent ON remote(parent, name_key);
    CREATE INDEX local_key ON local(parent, name_key, folder);",
    // 15: operations the drive refused for good.
    "CREATE TABLE refused (
        folder  INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id      INTEGER NOT NULL,                     -- nodes.id
        op      TEXT NOT NULL,                        -- the operation's kind
        key     TEXT NOT NULL,                        -- what it sends or fetches, as the engine
                                                      -- keys it: another is another operation
        refused INTEGER NOT NULL,                     -- 0: one strike (a download whose bytes
                                                      -- didn't match once), 1: refused
        why     TEXT NOT NULL,
        at      INTEGER NOT NULL,                     -- Unix ms
        PRIMARY KEY (id, folder, op)
    ) WITHOUT ROWID;
    CREATE TRIGGER refused_gone AFTER DELETE ON refused
        BEGIN INSERT INTO gone VALUES (old.id); END;",
    // 16: files the identity said once aren't there.
    "CREATE TABLE gone_suspects (
        file_id     BLOB PRIMARY KEY,
        version_tag BLOB,                             -- the version this device knew; NULL: none
        at          INTEGER NOT NULL                  -- Unix ms, this device's clock
    ) WITHOUT ROWID;",
    // 17: rows this client can't read as nodes.
    "CREATE TABLE unreadable (
        file_id     BLOB PRIMARY KEY,
        version_tag BLOB NOT NULL,                    -- the version that didn't read
        node        BLOB,                             -- its uniqueId and groupId, where they read
        parent      BLOB
    ) WITHOUT ROWID;",
    // 18: each dirty mark's version: a plan clears only the marks it read.
    "ALTER TABLE dirty ADD COLUMN seq INTEGER NOT NULL DEFAULT 0;",
    // 19: the files not hashed yet, which every plan holds what they are in for.
    "CREATE INDEX local_unhashed ON local(folder) WHERE hash IS NULL AND kind = 0;",
    // 20: the guard's held deletes, out of the dirty set until answered.
    "CREATE TABLE held_deletes (
        folder INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id     INTEGER NOT NULL,
        PRIMARY KEY (id, folder)
    ) WITHOUT ROWID;",
    // 21: each folder's count of base files, kept by triggers.
    "CREATE TABLE base_files (
        folder INTEGER PRIMARY KEY REFERENCES folders(id) ON DELETE CASCADE,
        n      INTEGER NOT NULL
    );
    CREATE TRIGGER base_file_in AFTER INSERT ON base WHEN new.kind = 0 BEGIN
        INSERT INTO base_files (folder, n) VALUES (new.folder, 1)
            ON CONFLICT (folder) DO UPDATE SET n = n + 1;
    END;
    CREATE TRIGGER base_file_out AFTER DELETE ON base WHEN old.kind = 0 BEGIN
        UPDATE base_files SET n = n - 1 WHERE folder = old.folder;
    END;
    CREATE TRIGGER base_file_kind AFTER UPDATE OF kind, folder ON base
        WHEN (old.kind = 0 OR new.kind = 0) AND (old.kind != new.kind OR old.folder != new.folder)
    BEGIN
        UPDATE base_files SET n = n - 1 WHERE folder = old.folder AND old.kind = 0;
        INSERT INTO base_files (folder, n) SELECT new.folder, 1 WHERE new.kind = 0
            ON CONFLICT (folder) DO UPDATE SET n = n + 1;
    END;
    INSERT INTO base_files (folder, n) SELECT folder, count(*) FROM base
        WHERE kind = 0 AND folder IN (SELECT id FROM folders) GROUP BY folder;",
    // 22: new files hashed as they are sent, left out of the files not hashed yet.
    "ALTER TABLE local ADD COLUMN send_hash INTEGER NOT NULL DEFAULT 0;
    DROP INDEX local_unhashed;
    CREATE INDEX local_unhashed ON local(folder)
        WHERE hash IS NULL AND kind = 0 AND send_hash = 0;",
    // 23: no count of base files kept on disk: its row was a page more in the log per file
    // synced (each connection keeps its count, `ReadTx::base_file_count`).
    "DROP TRIGGER base_file_in;
    DROP TRIGGER base_file_out;
    DROP TRIGGER base_file_kind;
    DROP TABLE base_files;",
    // 24: local's name lookups and its unique names in one index: `local_key` is the unique
    // one's start. The table made again with it (an index's columns can't change).
    "CREATE TABLE local_new (
        folder     INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id         INTEGER NOT NULL,
        parent     INTEGER NOT NULL,
        name       TEXT NOT NULL,
        kind       INTEGER NOT NULL,
        size       INTEGER NOT NULL,
        mtime_ns   INTEGER NOT NULL,
        ctime_ns   INTEGER NOT NULL,
        volume     INTEGER NOT NULL,
        file_id    INTEGER NOT NULL,
        file_id_hi INTEGER,
        executable INTEGER,
        hash       BLOB,
        tags       TEXT,
        name_key   INTEGER NOT NULL DEFAULT 0,
        send_hash  INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (id, folder),
        UNIQUE (parent, name_key, name, folder)
    ) WITHOUT ROWID;
    INSERT INTO local_new SELECT folder, id, parent, name, kind, size, mtime_ns, ctime_ns,
        volume, file_id, file_id_hi, executable, hash, tags, name_key, send_hash FROM local
        WHERE folder IN (SELECT id FROM folders);
    DROP TABLE local;
    ALTER TABLE local_new RENAME TO local;
    CREATE INDEX local_file_id ON local(file_id, folder);
    CREATE INDEX local_unhashed ON local(folder)
        WHERE hash IS NULL AND kind = 0 AND send_hash = 0;
    CREATE TRIGGER local_gone AFTER DELETE ON local
        BEGIN INSERT INTO gone VALUES (old.id), (old.parent); END;
    CREATE TRIGGER local_regone AFTER UPDATE OF id, parent ON local
        WHEN old.id IS NOT new.id OR old.parent IS NOT new.parent
        BEGIN INSERT INTO gone VALUES (old.id), (old.parent); END;",
    // 25: the dirty set keyed by folder first: a folder's reads of its marks (its pages, its
    // counts, each sync) read past no other folder's (20,000 of a role folder's made an idle
    // sync of the main folder ~30 times dearer). The table made again with it.
    "CREATE TABLE dirty_new (
        folder INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
        id     INTEGER NOT NULL,
        seq    INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (folder, id)
    ) WITHOUT ROWID;
    INSERT INTO dirty_new SELECT folder, id, seq FROM dirty
        WHERE folder IN (SELECT id FROM folders) ORDER BY folder, id;
    INSERT INTO gone SELECT id FROM dirty WHERE folder NOT IN (SELECT id FROM folders);
    DROP TABLE dirty;
    ALTER TABLE dirty_new RENAME TO dirty;
    CREATE TRIGGER dirty_gone AFTER DELETE ON dirty
        BEGIN INSERT INTO gone VALUES (old.id); END;",
    // 26: a base's content state 3 (wanted: its item went into a conflict copy), which an
    // older client can't read: it refuses the DB as newer than its own.
    "-- base.content_state 3",
    // 27: a folder's kind (0 main, 1 role, 2 Desktop): until now the main folder held the
    // drive's root and every other folder a role folder.
    "ALTER TABLE folders ADD COLUMN kind INTEGER NOT NULL DEFAULT 1;
    UPDATE folders SET kind = 0 WHERE top = X'2a1c0d558ad3417ea5d742c3d0baba0e';",
    // 28: the whole feed is read again, once (`keys::REREADING`): a version's time is the
    // server's `versionUpdated` now, and the store may hold a share change's time for one it
    // first read after it (filesync #385). Each row read again takes the server's time where
    // it matters (`confirm_removed`, `refresh_time`).
    "INSERT OR REPLACE INTO kv (key, value) VALUES ('remote.rereading', '1');",
    // 29: whether this identity may change a node of another identity's drive (its share
    // gives `Write`), as the feed's headers say. What a share's DB holds was read before
    // they were kept: its feed is read again, once (`keys::REREADING`), each row taking what
    // its header says. An identity's own drive has no such rows, and isn't read again.
    "ALTER TABLE remote ADD COLUMN writable INTEGER NOT NULL DEFAULT 0;
    INSERT OR REPLACE INTO kv (key, value)
        SELECT 'remote.rereading', '1' WHERE EXISTS (SELECT 1 FROM kv WHERE key = 'remote.shared');",
    // 30: a base row's kind in `base_parent`: a folder's base files are counted from the index
    // alone. Without it the count went through the index to each row of every folder for its
    // kind, reading more than the DB's size at each sync with work (filesync #595). No page
    // more is written per file synced for it. The index is made again, once: a read of the
    // base (25 MB), 2 MB of log and 0.2 to 0.8 s per 100,000 base rows.
    // The removed folders in an index of their own: what a folder's removal took along is
    // asked of them at each sync with work, and Recently deleted holds a large delete's rows
    // for weeks. An entry per removed folder, none per file: a page (5 kB) more in the log
    // for a folder's removal committed alone, 2 kB each at 100 a commit. Made once from a
    // read of Recently deleted (16 MB at 100,000 rows).
    "DROP INDEX base_parent;
    CREATE INDEX base_parent ON base(parent, name_key, folder, kind);
    CREATE INDEX removed_folders ON removed(node, removed_at) WHERE kind = 1;",
];

/// The version this client makes and reads.
pub(crate) const VERSION: u32 = BASE + MIGRATIONS.len() as u32;

pub(crate) fn user_version(conn: &Connection) -> Result<u32> {
    Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
}

/// Refuses a DB this client can't use (0 is a new one).
pub(crate) fn check(version: u32) -> Result<()> {
    if version > VERSION {
        Err(StateError::TooNew {
            found: version,
            supported: VERSION,
        })
    } else if version != 0 && version < BASE {
        Err(StateError::TooOld { found: version })
    } else {
        Ok(())
    }
}

/// SQLite's plan for `sql` in a new DB, a line per step (`$F`: folder 1). The planner has no
/// statistics to go by, so the schema alone decides it.
#[cfg(test)]
pub(crate) fn plan(sql: &str) -> Result<Vec<String>> {
    let mut conn = Connection::open_in_memory()?;
    apply(&mut conn)?;
    let mut st = conn.prepare(&format!("EXPLAIN QUERY PLAN {}", sql.replace("$F", "1")))?;
    // (Its parameters unbound: a plan needs none.)
    let unbound = vec![rusqlite::types::Null; st.parameter_count()];
    let steps = st.query_map(rusqlite::params_from_iter(unbound), |r| r.get(3))?;
    Ok(steps.collect::<rusqlite::Result<_>>()?)
}

/// A DB's parts ([`parts`]).
type Parts = BTreeSet<(String, String, String)>;

/// Every table's columns, and every index and trigger, of the DB `conn` has: (`table`,
/// table, column), (`index`, name, "") and (`trigger`, name, ""). SQLite's own left out.
fn parts(conn: &Connection) -> Result<Parts> {
    let mut st = conn.prepare(
        "SELECT m.type, m.name, p.name FROM sqlite_schema m, pragma_table_info(m.name) p
             WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite_%'
         UNION ALL
         SELECT type, name, '' FROM sqlite_schema
             WHERE type IN ('index', 'trigger') AND name NOT LIKE 'sqlite_%'",
    )?;
    let all = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(all.collect::<rusqlite::Result<_>>()?)
}

/// Refuses ([`StateError::Damaged`]) a DB at [`VERSION`] that lacks a part of [`SCHEMA`]
/// ([`parts`]): a table, a column, an index or a trigger.
pub(crate) fn check_schema(conn: &Connection) -> Result<()> {
    // Made at each check, once per account start (~1 ms), not kept.
    let wanted = {
        let made = Connection::open_in_memory()?;
        made.execute_batch(SCHEMA)?;
        parts(&made)?
    };
    let have = parts(conn)?;
    let missing: Vec<String> = wanted
        .difference(&have)
        .map(|(kind, name, column)| match kind.as_str() {
            "table" => format!("{name}.{column}"),
            _ => format!("{kind} {name}"),
        })
        .collect();
    match missing.is_empty() {
        true => Ok(()),
        false => Err(StateError::Damaged(format!(
            "its schema lacks {}",
            missing.join(", ")
        ))),
    }
}

/// `sibling_hash(name)` in SQL: what migration 14 fills the new columns with.
fn sibling_hash_in_sql(conn: &Connection) -> Result<()> {
    use rusqlite::functions::FunctionFlags;
    conn.create_scalar_function(
        "sibling_hash",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(hbsync_namemap::sibling_hash(&ctx.get::<String>(0)?)),
    )?;
    Ok(())
}

/// The error `e` of the migration to version `to`: SQLite saying a table, column, index or
/// trigger isn't there (`no such table`, `no such column`), or is there already (`duplicate
/// column name`, `already exists`), means the DB lacks a part of its version's schema or has
/// one it shouldn't: damaged ([`StateError::Damaged`]), as the schema check finds a DB of this
/// version that lacks one. Any other error as it is: busy, the disk full, I/O, or a bug (a
/// migration's own SQL, which `the_schema_is_what_an_upgrade_makes` runs).
fn lacking(e: rusqlite::Error, to: u32) -> StateError {
    // A statement's error comes with its place in the SQL (`SqlInputError`) or without.
    let said = match &e {
        rusqlite::Error::SqliteFailure(f, said)
            if f.extended_code == rusqlite::ffi::SQLITE_ERROR =>
        {
            said.as_deref()
        }
        rusqlite::Error::SqlInputError { error, msg, .. }
            if error.extended_code == rusqlite::ffi::SQLITE_ERROR =>
        {
            Some(msg.as_str())
        }
        _ => None,
    };
    let schema = ["no such ", "duplicate column name", "already exists"];
    match said {
        Some(said) if schema.iter().any(|s| said.contains(s)) => {
            StateError::Damaged(format!("its upgrade to version {to} failed: {e}"))
        }
        _ => e.into(),
    }
}

/// Makes a new DB, or brings one of [`BASE`] or later up to [`VERSION`].
pub(crate) fn apply(conn: &mut Connection) -> Result<()> {
    let seen = user_version(conn)?;
    check(seen)?;
    if seen == VERSION {
        return Ok(());
    }
    // Another connection may be creating or migrating the same DB: decide again under the
    // write lock.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = user_version(&tx)?;
    check(current)?;
    if current == VERSION {
        return Ok(());
    }
    if current == 0 {
        tx.execute_batch(SCHEMA)?;
        // Its own random id: a listing of its Recently deleted names it, so one of another DB
        // of the identity (made again) is told apart.
        tx.execute(
            "INSERT INTO kv (key, value) VALUES ('db.id', lower(hex(randomblob(16))))",
            [],
        )?;
    } else {
        sibling_hash_in_sql(&tx)?;
        for (sql, to) in MIGRATIONS[(current - BASE) as usize..]
            .iter()
            .zip(current + 1..)
        {
            tx.execute_batch(sql).map_err(|e| lacking(e, to))?;
        }
    }
    tx.pragma_update(None, "user_version", VERSION)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applying_twice_changes_nothing() -> Result<()> {
        let mut conn = Connection::open_in_memory()?;
        apply(&mut conn)?;
        conn.execute("INSERT INTO kv (key, value) VALUES ('k', 'v')", [])?;
        apply(&mut conn)?;
        assert_eq!(user_version(&conn)?, VERSION);
        let value: String =
            conn.query_row("SELECT value FROM kv WHERE key = 'k'", [], |r| r.get(0))?;
        assert_eq!(value, "v");
        Ok(())
    }

    /// A DB has its own id from its first open on: one at the latest version without one (or
    /// with an empty one) gets one; one that has one keeps it.
    #[test]
    fn every_db_has_its_own_id() -> Result<()> {
        let id = |conn: &Connection| -> Result<String> {
            Ok(conn.query_row("SELECT value FROM kv WHERE key = 'db.id'", [], |r| r.get(0))?)
        };
        let mut conn = Connection::open_in_memory()?;
        apply(&mut conn)?;
        let first = id(&conn)?;
        assert_eq!(first.len(), 32);
        apply(&mut conn)?;
        assert_eq!(id(&conn)?, first, "kept");
        let mut other = Connection::open_in_memory()?;
        apply(&mut other)?;
        assert_ne!(id(&other)?, first);
        Ok(())
    }

    /// A DB at version 13 gets each row's sibling hash, on every side.
    #[test]
    fn version_13_gets_sibling_hashes() -> Result<()> {
        let mut conn = version_13()?;
        conn.execute_batch(
            "INSERT INTO folders (top, path, marker, added_at) VALUES (x'00', '/f', 'm', 0);
             INSERT INTO base (folder, id, parent, name, kind, remote_file_id, version_tag)
                 VALUES (1, 2, 1, 'Report.pdf', 0, x'01', x'02');
             INSERT INTO local (folder, id, parent, name, kind, size, mtime_ns, ctime_ns,
                 volume, file_id) VALUES (1, 2, 1, 'a\u{F022}b', 0, 0, 0, 0, 0, 0);
             INSERT INTO remote (id, file_id, version_tag, parent, kind, name)
                 VALUES (2, x'01', x'02', 1, 0, 'REPORT.pdf');",
        )?;
        apply(&mut conn)?;
        let key = |table: &str| -> Result<i32> {
            Ok(conn.query_row(&format!("SELECT name_key FROM {table}"), [], |r| r.get(0))?)
        };
        let report = hbsync_namemap::sibling_hash("report.pdf");
        assert_eq!(key("base")?, report);
        assert_eq!(key("remote")?, report);
        assert_eq!(key("local")?, hbsync_namemap::sibling_hash("a:b"));
        Ok(())
    }

    /// One brought up from version 13 has every part of the schema a new one has.
    #[test]
    fn an_upgraded_db_passes_the_schema_check() -> Result<()> {
        let mut conn = version_13()?;
        assert!(matches!(check_schema(&conn), Err(StateError::Damaged(_))));
        apply(&mut conn)?;
        check_schema(&conn)
    }

    /// One of version 13 lacking a table or a column a migration reads, or with one a
    /// migration adds, is damaged (set aside as the account starts), not an error of the
    /// upgrade; nothing of it is changed.
    #[test]
    fn a_version_13_db_lacking_a_part_is_damaged() -> Result<()> {
        let spoiled = [
            "DROP TABLE remote",
            "DROP TABLE dirty",
            // Read by migration 24 (`INSERT … SELECT`: an error with its place in the SQL).
            "ALTER TABLE local DROP COLUMN tags",
            "ALTER TABLE base ADD COLUMN name_key INTEGER",
            "CREATE TABLE refused (id INTEGER)",
        ];
        for sql in spoiled {
            let mut conn = version_13()?;
            conn.execute_batch(sql)?;
            let e = apply(&mut conn).expect_err("upgraded");
            assert!(matches!(e, StateError::Damaged(_)), "{sql}: {e:?}");
            assert_eq!(e.unusable(), Some(crate::Unusable::Corrupt));
            assert_eq!(user_version(&conn)?, 13, "{sql}");
        }
        Ok(())
    }

    /// One from before 0.7 (6: 0.6.0's; 12: the last before 0.7; 4: one DB per folder) isn't
    /// upgraded.
    #[test]
    fn a_db_from_before_0_7_is_refused() -> Result<()> {
        for found in [6, 12, 4] {
            let mut conn = Connection::open_in_memory()?;
            conn.pragma_update(None, "user_version", found)?;
            assert!(matches!(
                apply(&mut conn),
                Err(StateError::TooOld { found: f }) if f == found
            ));
        }
        Ok(())
    }

    /// A DB of 0.7.0 or 0.7.1 (version 13), as SQLite keeps its schema.
    fn version_13() -> Result<Connection> {
        frozen(include_str!("v13.sql"), 13)
    }

    /// A DB of 0.9.0 or 0.9.1 (version 24), as SQLite keeps its schema.
    fn version_24() -> Result<Connection> {
        frozen(include_str!("v24.sql"), 24)
    }

    /// A DB of 0.50.0 to 0.51.2 (version 29), as SQLite keeps its schema.
    fn version_29() -> Result<Connection> {
        frozen(include_str!("v29.sql"), 29)
    }

    /// `conn`, of version 13 or later, brought up to version `to`.
    fn up_to(conn: &Connection, to: u32) -> Result<()> {
        sibling_hash_in_sql(conn)?;
        let from = user_version(conn)?;
        for sql in &MIGRATIONS[(from - BASE) as usize..(to - BASE) as usize] {
            conn.execute_batch(sql)?;
        }
        conn.pragma_update(None, "user_version", to)?;
        Ok(())
    }

    /// The frozen schema `sql` of `version`.
    fn frozen(sql: &str, version: u32) -> Result<Connection> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(sql)?;
        conn.pragma_update(None, "user_version", version)?;
        Ok(conn)
    }

    /// Everything SQLite knows of a schema: each table's columns (type, NOT NULL, default,
    /// key), its foreign keys, whether it has rowids and whether they are AUTOINCREMENT (never
    /// handed out again); each index's table, columns, order, uniqueness and origin; each
    /// trigger's SQL. Not how the SQL was spelled: a table a migration changed keeps its first
    /// `CREATE` with the changes appended.
    fn shape(conn: &Connection) -> Result<Vec<String>> {
        // Each row's values, in Debug form (NULL apart from 0, text apart from numbers).
        let rows = |sql: &str| -> Result<Vec<String>> {
            let mut st = conn.prepare(sql)?;
            let n = st.column_count();
            let all = st.query_map([], |r| {
                (0..n)
                    .map(|i| Ok(format!("{:?}", r.get::<_, rusqlite::types::Value>(i)?)))
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map(|v| v.join(" "))
            })?;
            Ok(all.collect::<rusqlite::Result<_>>()?)
        };
        let names = |sql: &str| -> Result<Vec<String>> {
            let mut st = conn.prepare(sql)?;
            let all = st.query_map([], |r| r.get::<_, String>(0))?;
            Ok(all.collect::<rusqlite::Result<_>>()?)
        };
        let mut out = Vec::new();
        for t in names("SELECT name FROM pragma_table_list WHERE schema = 'main' ORDER BY name")? {
            out.push(format!("table {t} (type, ncol, wr, strict): {:?}", rows(&format!(
                "SELECT type, ncol, wr, strict FROM pragma_table_list('{t}') WHERE schema = 'main'"
            ))?));
            out.push(format!(
                "  columns {:?}",
                rows(&format!("SELECT * FROM pragma_table_xinfo('{t}')"))?
            ));
            out.push(format!(
                "  keys {:?}",
                rows(&format!("SELECT * FROM pragma_foreign_key_list('{t}')"))?
            ));
            out.push(format!(
                "  autoincrement {:?}",
                rows(&format!(
                    "SELECT sql LIKE '%AUTOINCREMENT%' FROM sqlite_master \
                     WHERE type = 'table' AND name = '{t}'"
                ))?
            ));
            for i in names(&format!(
                "SELECT name FROM pragma_index_list('{t}') ORDER BY name"
            ))? {
                out.push(format!(
                    "  index {i} {:?} {:?}",
                    rows(&format!(
                        "SELECT \"unique\", origin, partial FROM pragma_index_list('{t}') WHERE name = '{i}'"
                    ))?,
                    rows(&format!("SELECT * FROM pragma_index_xinfo('{i}')"))?
                ));
            }
        }
        // Without comments or layout; a partial index's condition too.
        let partial = "SELECT sql FROM sqlite_master WHERE type = 'index' AND sql LIKE '%WHERE%' \
             ORDER BY name";
        let triggers = "SELECT sql FROM sqlite_master WHERE type = 'trigger' ORDER BY name";
        for sql in names(partial)?.into_iter().chain(names(triggers)?) {
            let code = sql
                .lines()
                .map(|l| l.split("--").next().unwrap_or_default());
            out.push(
                code.flat_map(str::split_whitespace)
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
        Ok(out)
    }

    /// A new DB and one of 0.7.1, 0.9.1 or 0.51.2 (version 29) brought up to date have the same
    /// schema: [`SCHEMA`] is what the migrations from them made.
    #[test]
    fn the_schema_is_what_an_upgrade_makes() -> Result<()> {
        let mut new = Connection::open_in_memory()?;
        apply(&mut new)?;
        let new = shape(&new)?;
        assert!(new.len() > 20, "{new:#?}");
        for mut upgraded in [version_13()?, version_24()?, version_29()?] {
            apply(&mut upgraded)?;
            assert_eq!(user_version(&upgraded)?, VERSION);
            assert_eq!(new, shape(&upgraded)?);
        }
        Ok(())
    }

    /// Whether the DB asks for its feed to be read from its beginning.
    fn asked(conn: &Connection) -> Result<bool> {
        Ok(conn
            .prepare("SELECT 1 FROM kv WHERE key = 'remote.rereading'")?
            .exists([])?)
    }

    /// An upgrade asks for the whole feed to be read again, once (migration 28: a version's
    /// time is the server's `versionUpdated`, and a row read again takes it); a new DB has
    /// nothing to read again.
    #[test]
    fn an_upgrade_reads_the_feed_again_and_a_new_db_doesnt() -> Result<()> {
        let mut new = Connection::open_in_memory()?;
        apply(&mut new)?;
        assert!(!asked(&new)?);
        for mut upgraded in [version_13()?, version_24()?] {
            apply(&mut upgraded)?;
            assert!(asked(&upgraded)?);
        }
        Ok(())
    }

    /// A DB of what another identity shares has its feed read again, once, by the upgrade
    /// that keeps whether a node may be changed (migration 29): each row read again takes
    /// what its header says. An identity's own drive isn't read again for it.
    #[test]
    fn a_shares_db_reads_its_feed_again_for_what_may_be_changed() -> Result<()> {
        for shared in [true, false] {
            // As of the version before it, its feed read again since: nothing asked.
            let mut conn = version_24()?;
            up_to(&conn, 28)?;
            conn.execute("DELETE FROM kv WHERE key = 'remote.rereading'", [])?;
            if shared {
                conn.execute(
                    "INSERT INTO kv (key, value) VALUES ('remote.shared', '1')",
                    [],
                )?;
            }
            assert!(!asked(&conn)?);
            apply(&mut conn)?;
            assert_eq!(user_version(&conn)?, VERSION);
            assert_eq!(asked(&conn)?, shared);
            let writable: i64 =
                conn.query_row("SELECT COUNT(*) FROM remote WHERE writable = 1", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(writable, 0);
        }
        Ok(())
    }

    /// The dirty set keyed by folder first keeps every folder's marks; a removed folder's
    /// leftovers go, their node ids to be collected. What goes from it later frees its ids too.
    #[test]
    fn the_dirty_set_keeps_its_marks_keyed_by_folder() -> Result<()> {
        for mut conn in [version_13()?, version_24()?] {
            // A mark of a folder that is no more: left by a removal with foreign keys off.
            conn.execute_batch(
                "PRAGMA foreign_keys = OFF;
                 INSERT INTO folders (top, path, marker, added_at) VALUES (x'00', '/f', 'm', 0);
                 INSERT INTO folders (top, path, marker, added_at) VALUES (x'01', '/d', 'm', 0);
                 INSERT INTO dirty (folder, id) VALUES (1, 7), (2, 3), (2, 7), (9, 4);
                 PRAGMA foreign_keys = ON;",
            )?;
            apply(&mut conn)?;
            let marks: Vec<(i64, i64)> = conn
                .prepare("SELECT folder, id FROM dirty")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            assert_eq!(marks, [(1, 7), (2, 3), (2, 7)]);
            let gone = |conn: &Connection| -> Result<Vec<i64>> {
                Ok(conn
                    .prepare("SELECT id FROM gone")?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?)
            };
            assert_eq!(gone(&conn)?, [4]);
            conn.execute("DELETE FROM dirty WHERE folder = 2 AND id = 3", [])?;
            assert_eq!(gone(&conn)?, [4, 3]);
        }
        Ok(())
    }
}
