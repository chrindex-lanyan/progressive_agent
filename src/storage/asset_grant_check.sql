SELECT EXISTS(SELECT 1 FROM session_asset_sources a WHERE a.kind='input_image' AND NOT EXISTS (
    SELECT 1 FROM inputs i WHERE i.session_id=a.session_id AND i.id=a.source_id AND i.origin='user'
      AND json_extract(i.images_json,'$['||a.ordinal||'].asset.sha256')=a.sha256
      AND json_extract(i.images_json,'$['||a.ordinal||'].asset.bytes')=a.bytes
      AND json_extract(i.images_json,'$['||a.ordinal||'].media_type')=a.media_type))
 OR EXISTS(SELECT 1 FROM inputs i,json_each(i.images_json) j WHERE i.origin='user' AND NOT EXISTS (
    SELECT 1 FROM session_asset_sources a WHERE a.session_id=i.session_id AND a.kind='input_image' AND a.source_id=i.id AND a.ordinal=j.key))
 OR EXISTS(SELECT 1 FROM session_asset_sources a WHERE a.kind='tool_artifact' AND NOT EXISTS (
    SELECT 1 FROM event_index e WHERE e.session_id=a.session_id AND e.event_id=a.source_id))
 OR EXISTS(SELECT 1 FROM session_asset_grants g WHERE NOT EXISTS (
    SELECT 1 FROM workspaces w JOIN sessions s ON s.id=g.source_session_id AND s.workspace_id=w.id
    JOIN sessions c ON c.id=g.consumer_session_id AND c.workspace_id=w.id
    JOIN session_metadata sm ON sm.session_id=s.id AND sm.lifecycle='active'
    JOIN session_metadata cm ON cm.session_id=c.id AND cm.lifecycle='active'
    JOIN session_asset_sources a ON a.session_id=s.id AND a.kind=g.kind AND a.source_id=g.source_id AND a.ordinal=g.ordinal
    WHERE w.id=g.workspace_id AND w.lifecycle='active' AND s.id<>c.id AND a.sha256=g.sha256 AND a.bytes=g.bytes
      AND g.evidence_id=CASE WHEN a.kind='tool_artifact' THEN a.source_id ELSE (SELECT consumed_by FROM inputs WHERE id=a.source_id AND session_id=a.session_id) END)
    OR EXISTS(SELECT 1 FROM session_retirements r WHERE r.session_id IN(g.source_session_id,g.consumer_session_id)))
 OR EXISTS(SELECT 1 FROM (SELECT workspace_id FROM attachment_grants UNION ALL SELECT workspace_id FROM session_asset_grants) GROUP BY workspace_id HAVING count(*)>128)
