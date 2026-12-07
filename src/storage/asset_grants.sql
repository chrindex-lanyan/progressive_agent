CREATE TABLE session_asset_sources (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK(kind IN ('input_image','tool_artifact')),
    source_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 127),
    sha256 TEXT NOT NULL CHECK(length(sha256)=64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
    bytes INTEGER NOT NULL CHECK(bytes>=0),
    media_type TEXT NOT NULL,
    call_id TEXT,
    CHECK ((kind='tool_artifact')=(call_id IS NOT NULL)),
    UNIQUE(session_id,kind,source_id,ordinal)
);
CREATE INDEX session_asset_sources_hash ON session_asset_sources(sha256,session_id,bytes);
CREATE INDEX session_asset_sources_session ON session_asset_sources(session_id);
CREATE TABLE session_asset_grants (
    grant_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    source_session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    consumer_session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    kind TEXT NOT NULL, source_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
    sha256 TEXT NOT NULL, bytes INTEGER NOT NULL, evidence_id TEXT NOT NULL,
    created_by TEXT NOT NULL, created_at TEXT NOT NULL,
    CHECK (source_session_id<>consumer_session_id),
    UNIQUE(source_session_id,consumer_session_id,kind,source_id,ordinal),
    FOREIGN KEY(source_session_id,kind,source_id,ordinal)
      REFERENCES session_asset_sources(session_id,kind,source_id,ordinal) ON DELETE CASCADE
);
CREATE INDEX session_asset_grants_consumer ON session_asset_grants(consumer_session_id);
CREATE INDEX session_asset_grants_workspace ON session_asset_grants(workspace_id);
CREATE TRIGGER session_asset_grants_session_inactive AFTER UPDATE OF lifecycle ON session_metadata
    WHEN NEW.lifecycle<>'active' BEGIN
    DELETE FROM session_asset_grants WHERE source_session_id=NEW.session_id OR consumer_session_id=NEW.session_id;
END;
CREATE TRIGGER session_asset_grants_retirement AFTER INSERT ON session_retirements BEGIN
    DELETE FROM session_asset_grants WHERE source_session_id=NEW.session_id OR consumer_session_id=NEW.session_id;
END;
CREATE TRIGGER session_asset_grants_workspace_inactive AFTER UPDATE OF lifecycle ON workspaces
    WHEN NEW.lifecycle<>'active' BEGIN
    DELETE FROM session_asset_grants WHERE workspace_id=NEW.id;
END;
