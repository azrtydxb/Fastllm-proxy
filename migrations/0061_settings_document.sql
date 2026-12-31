-- Configuration owned by one document (`PUT /admin/settings`).
--
-- A front that keeps the gateway's configuration in its own file sends all of
-- it at once. Applying that means deleting what the document no longer names,
-- so each row has to say whether the document put it there: rows made by hand
-- are never touched.
ALTER TABLE providers       ADD COLUMN from_settings boolean NOT NULL DEFAULT false;
ALTER TABLE provider_models ADD COLUMN from_settings boolean NOT NULL DEFAULT false;
ALTER TABLE frontend_models ADD COLUMN from_settings boolean NOT NULL DEFAULT false;
ALTER TABLE principals      ADD COLUMN from_settings boolean NOT NULL DEFAULT false;
ALTER TABLE roles           ADD COLUMN from_settings boolean NOT NULL DEFAULT false;

-- At most one row. The digest is of the bytes received, so whoever sent the
-- document can tell whether it is still the one in force without reading back
-- the credentials in it.
CREATE TABLE settings_document (
    only_row   boolean PRIMARY KEY DEFAULT true CHECK (only_row),
    digest     text NOT NULL,
    applied_at timestamptz NOT NULL DEFAULT now()
);
