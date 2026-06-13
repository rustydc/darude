-- Principal kinds: humans and agent service accounts.
--
-- An agent service account is a principal in the same users table —
-- shareable by handle exactly like a human — but with one structural
-- difference: its root cap is PARENTED to the owning user's root cap
-- (interior rooting), where a human's root is parentless. Only humans
-- are roots of authority; an agent's entire authority is, by
-- construction, a visible, severable subtree of its owner's.
--
-- Agents have no credentials row, so they can never log in; they hold
-- authority only through caps granted to them.

ALTER TABLE users ADD COLUMN kind TEXT NOT NULL DEFAULT 'user';

UPDATE schema_meta SET value = '27' WHERE key = 'version';
