-- Multi-grain packages: an app_instance now records WHICH grain
-- template within its package it runs. Legacy single-grain
-- (auto-promoted) packages use the synthesized id "main", so
-- existing rows backfill to that.

ALTER TABLE app_instances ADD COLUMN grain_id TEXT NOT NULL DEFAULT 'main';

UPDATE schema_meta SET value = '10' WHERE key = 'version';
