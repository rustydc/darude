PRAGMA foreign_keys=ON;
BEGIN;
CREATE TABLE IF NOT EXISTS people(
    id INTEGER PRIMARY KEY,
    identity TEXT UNIQUE NOT NULL,
    name TEXT NOT NULL,
    avatar INTEGER NOT NULL
);
-- Optional profile metadata. Both humans and service accounts use their
-- Darude user ID as the people.identity key, independent of transport.
CREATE TABLE IF NOT EXISTS darude_agents(
    person INTEGER PRIMARY KEY REFERENCES people,
    handle TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS custom_emoji(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT UNIQUE NOT NULL,
    creator INTEGER NOT NULL REFERENCES people,
    mime TEXT NOT NULL,
    data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS rooms(
    id INTEGER PRIMARY KEY,
    name TEXT COLLATE NOCASE UNIQUE,
    topic TEXT NOT NULL DEFAULT '',
    a INTEGER REFERENCES people,
    b INTEGER REFERENCES people,
    UNIQUE(a,b),
    CHECK ((name IS NOT NULL AND a IS NULL AND b IS NULL)
        OR (name IS NULL AND a IS NOT NULL AND b IS NOT NULL AND a < b))
);
-- A private channel has a creator. A group DM has a fixed, canonical
-- participant set. Existing public channels and pairs need no migration.
CREATE TABLE IF NOT EXISTS restricted_rooms(
    room INTEGER PRIMARY KEY REFERENCES rooms,
    creator INTEGER REFERENCES people,
    group_key TEXT UNIQUE,
    CHECK ((creator IS NULL) != (group_key IS NULL))
);
CREATE TABLE IF NOT EXISTS room_members(
    room INTEGER NOT NULL REFERENCES restricted_rooms,
    person INTEGER NOT NULL REFERENCES people,
    PRIMARY KEY(room,person)
);
CREATE VIEW IF NOT EXISTS conversations AS
    SELECT r.id,CASE WHEN x.group_key IS NULL THEN r.name END AS name,r.topic,r.a,r.b,
           r.a IS NULL AND x.room IS NULL AS public,x.creator,x.group_key IS NOT NULL AS groupDM
    FROM rooms r LEFT JOIN restricted_rooms x ON x.room=r.id;
-- Existing public channels without a known creator are owner-managed.
CREATE TABLE IF NOT EXISTS channel_info(
    room INTEGER PRIMARY KEY REFERENCES rooms,
    created_by INTEGER REFERENCES people,
    archived INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS sidebars(
    person INTEGER PRIMARY KEY REFERENCES people,
    revision INTEGER NOT NULL,
    sections TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS messages(
    id INTEGER PRIMARY KEY,
    room INTEGER NOT NULL REFERENCES rooms,
    author INTEGER NOT NULL REFERENCES people,
    parent INTEGER REFERENCES messages,
    body TEXT NOT NULL,
    created INTEGER NOT NULL,
    edited INTEGER,
    deleted INTEGER NOT NULL DEFAULT 0,
    pinned INTEGER NOT NULL DEFAULT 0,
    nonce TEXT NOT NULL,
    UNIQUE(author,nonce)
);
CREATE INDEX IF NOT EXISTS history ON messages(room,parent,id);
CREATE INDEX IF NOT EXISTS replies ON messages(parent,id);
-- A new id for each fetch keeps stale responses from replacing edited cards.
CREATE TABLE IF NOT EXISTS link_previews(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    message INTEGER UNIQUE NOT NULL REFERENCES messages ON DELETE CASCADE,
    title TEXT,
    description TEXT,
    thumbnail BLOB
);
CREATE TRIGGER IF NOT EXISTS clear_link_preview AFTER UPDATE OF body,deleted ON messages
BEGIN
    DELETE FROM link_previews WHERE message=NEW.id;
END;
CREATE TABLE IF NOT EXISTS files(
    message INTEGER PRIMARY KEY REFERENCES messages,
    name TEXT NOT NULL,
    mime TEXT NOT NULL,
    data BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS reactions(
    message INTEGER REFERENCES messages,
    person INTEGER REFERENCES people,
    emoji TEXT NOT NULL,
    PRIMARY KEY(message,person,emoji)
);
-- A personal index, without copies of message text or attachments. A message
-- can have multiple reasons to appear, but gets only one row per recipient.
CREATE TABLE IF NOT EXISTS activity(
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    person INTEGER NOT NULL REFERENCES people,
    message INTEGER NOT NULL REFERENCES messages,
    actor INTEGER NOT NULL REFERENCES people,
    kind TEXT NOT NULL,
    emoji TEXT NOT NULL DEFAULT '',
    created INTEGER NOT NULL,
    UNIQUE(message,actor,emoji,person)
);
CREATE INDEX IF NOT EXISTS activity_feed ON activity(person,seq);
CREATE TRIGGER IF NOT EXISTS remove_reaction_activity AFTER DELETE ON reactions
BEGIN
    DELETE FROM activity WHERE message=OLD.message AND actor=OLD.person AND emoji=OLD.emoji;
END;
CREATE TABLE IF NOT EXISTS saved(
    person INTEGER REFERENCES people,
    message INTEGER REFERENCES messages,
    PRIMARY KEY(person,message)
);
CREATE TABLE IF NOT EXISTS cursors(
    person INTEGER REFERENCES people,
    room INTEGER REFERENCES rooms,
    through INTEGER NOT NULL,
    PRIMARY KEY(person,room)
);
INSERT OR IGNORE INTO rooms(id,name,topic) VALUES
    (1,'general','Team updates and announcements'),
    (2,'ideas','New ideas, big or small'),
    (3,'random','A little bit of everything');
-- A fresh database, including a reinstall at the same origin, must have
-- a distinct namespace for local drafts and queued writes.
CREATE TABLE IF NOT EXISTS workspace(
    id INTEGER PRIMARY KEY CHECK(id=1), token TEXT NOT NULL
);
INSERT OR IGNORE INTO workspace VALUES(1,lower(hex(randomblob(16))));
CREATE TABLE IF NOT EXISTS alerts(
    person INTEGER REFERENCES people, room INTEGER REFERENCES rooms,
    level TEXT NOT NULL CHECK(level IN ('all','mentions','off')),
    PRIMARY KEY(person,room)
);
CREATE TABLE IF NOT EXISTS devices(
    endpoint TEXT PRIMARY KEY, person INTEGER NOT NULL REFERENCES people,
    p256dh TEXT NOT NULL, auth TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS channel_agents(
    room INTEGER REFERENCES rooms, bot INTEGER REFERENCES people,
    handle TEXT COLLATE NOCASE NOT NULL, shared INTEGER NOT NULL,
    PRIMARY KEY(room,bot), UNIQUE(room,handle)
);
CREATE TABLE IF NOT EXISTS agent_requests(
    message INTEGER PRIMARY KEY REFERENCES messages,
    bot INTEGER NOT NULL REFERENCES people,
    status TEXT NOT NULL
);
-- Retire the 0.2.0 built-in by identity, including renamed handles.
-- Keep its author row and messages for historical threads.
DELETE FROM channel_agents WHERE bot=(SELECT id FROM people WHERE identity='bot:scout');
-- Never replay a tool call whose result is unknown after a restart.
UPDATE agent_requests SET status='interrupted' WHERE status='working';
COMMIT;
