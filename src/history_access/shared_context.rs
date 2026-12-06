//! Temporary permission to page one other session's visible conversation.
use super::managed_text::ManagedTextRoute;
use super::*;
use chrono::{DateTime, Utc};
use serde_json::Value;

pub(crate) const OPEN: &str = "history.shared_context.open";
pub(crate) const GET: &str = "history.shared_context.get";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Source {
    pub(crate) source_workspace_id: Uuid,
    pub(crate) source_session_id: Uuid,
}
impl Source {
    pub(crate) fn from_plan(plan: &Value) -> Option<Self> {
        if plan["name"] != OPEN {
            return None;
        }
        serde_json::from_value(plan["arguments"].clone())
            .ok()
            .filter(Self::valid)
    }
    pub(crate) fn valid(&self) -> bool {
        !self.source_workspace_id.is_nil() && !self.source_session_id.is_nil()
    }
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReceiptSource {
    pub(crate) receiving_workspace: Uuid,
    pub(crate) receiving_session: Uuid,
    pub(crate) source: Source,
}
impl ReceiptSource {
    pub(crate) fn valid(&self, workspace: Uuid, session: Uuid) -> bool {
        self.source.valid()
            && !workspace.is_nil()
            && !session.is_nil()
            && self.receiving_session == session
            && self.receiving_workspace == workspace
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Lifetime {
    Once,
    TenMinutes,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cursor {
    pub(crate) seq: String,
    pub(crate) offset: usize,
}
impl Default for Cursor {
    fn default() -> Self {
        Self {
            seq: "1".into(),
            offset: 0,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageRequest {
    pub(crate) reading_id: Uuid,
    #[serde(default)]
    pub(crate) cursor: Cursor,
}
#[derive(Clone)]
struct Reading {
    through: String,
    next: Cursor,
}
#[derive(Clone)]
pub(super) struct Grant {
    pub(super) creator: Uuid,
    pub(super) source: ReceiptSource,
    call: Uuid,
    route: ManagedTextRoute,
    expires: Option<DateTime<Utc>>,
    started: bool,
    readings: BTreeMap<Uuid, Reading>,
}
impl Grant {
    fn active(&self) -> bool {
        self.expires.is_none_or(|expiry| Utc::now() < expiry)
    }
    fn can_open(&self, call: Uuid) -> bool {
        self.active()
            && !self.readings.contains_key(&call)
            && self.readings.len() < MAX_GRANTS_PER_CLIENT
            && ((self.expires.is_some() && self.started) || (!self.started && self.call == call))
    }
    fn request(&self, action: Value) -> Result<Value, RpcError> {
        self.route
            .supervisor("workbench.worker.context", "action", action)
    }
}
fn unavailable() -> RpcError {
    denied("shared_context_unavailable")
}

impl HistoryAccess {
    pub(crate) fn bind_context(
        &self,
        creator: Uuid,
        approval: Uuid,
        call: Uuid,
        source: ReceiptSource,
        route: ManagedTextRoute,
        lifetime: Lifetime,
        expires: Option<DateTime<Utc>>,
    ) -> Result<(), RpcError> {
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        if !source.valid(source.receiving_workspace, source.receiving_session)
            || state.fences.contains_key(&source.receiving_session)
            || self.workbench_route.get() != Some(&route.workspace_id)
            || route.workspace_id == source.source.source_workspace_id
            || route.operation_id != approval
            || (lifetime == Lifetime::TenMinutes) != expires.is_some()
            || expires
                .is_some_and(|t| t <= Utc::now() || t > Utc::now() + chrono::Duration::minutes(10))
        {
            return Err(unavailable());
        }
        if let Some(previous) = state.context.get(&approval) {
            return if previous.creator == creator
                && previous.source == source
                && previous.call == call
                && previous.route == route
                && previous.expires == expires
            {
                Ok(())
            } else {
                Err(unavailable())
            };
        }
        state.context.retain(|_, g| g.active());
        if state
            .context
            .values()
            .filter(|g| g.creator == creator)
            .count()
            >= MAX_GRANTS_PER_CLIENT
        {
            return Err(denied("shared_context_grant_limit"));
        }
        state.context.insert(
            approval,
            Grant {
                creator,
                source,
                call,
                route,
                expires,
                started: false,
                readings: BTreeMap::new(),
            },
        );
        Ok(())
    }
    pub(crate) fn revoke_context(&self, creator: Uuid, id: Uuid) {
        if let Ok(mut state) = self.state.lock()
            && state.context.get(&id).is_some_and(|g| g.creator == creator)
        {
            state.context.remove(&id);
        }
    }
    pub(crate) fn context_grant(&self, session: Uuid, source: Source, call: Uuid) -> Option<Uuid> {
        let state = self.state.lock().ok()?;
        if state.fences.contains_key(&session) {
            return None;
        }
        state
            .context
            .iter()
            .find(|(_, g)| {
                g.source.receiving_session == session
                    && g.source.source == source
                    && g.can_open(call)
            })
            .map(|(id, _)| *id)
    }
    pub(crate) fn open_context(
        &self,
        session: Uuid,
        grant_id: Uuid,
        call: Uuid,
    ) -> Result<Value, RpcError> {
        let grant = self
            .state
            .lock()
            .map_err(|_| unavailable())?
            .context
            .get(&grant_id)
            .filter(|g| g.source.receiving_session == session && g.can_open(call))
            .cloned()
            .ok_or_else(unavailable)?;
        let opened = grant.request(json!({"type":"context_open"}))?;
        let through = opened["through_seq"]
            .as_str()
            .filter(|s| s.parse::<u64>().is_ok())
            .ok_or_else(unavailable)?
            .to_owned();
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        if state.fences.contains_key(&session) {
            return Err(unavailable());
        }
        let live = state
            .context
            .get_mut(&grant_id)
            .filter(|g| g.source == grant.source && g.can_open(call))
            .ok_or_else(unavailable)?;
        live.started = true;
        live.readings.insert(
            call,
            Reading {
                through: through.clone(),
                next: Cursor::default(),
            },
        );
        Ok(
            json!({"reading_id":call,"source":grant.source.source,"through_seq":through,"cursor":Cursor::default()}),
        )
    }
    pub(crate) fn context_page(
        &self,
        session: Uuid,
        args: &PageRequest,
    ) -> Result<(Uuid, ReceiptSource, Value, Option<Cursor>), RpcError> {
        let grant = {
            let state = self.state.lock().map_err(|_| unavailable())?;
            if state.fences.contains_key(&session) {
                return Err(unavailable());
            }
            state
                .context
                .values()
                .find(|g| {
                    g.active()
                        && g.source.receiving_session == session
                        && g.readings
                            .get(&args.reading_id)
                            .is_some_and(|r| r.next == args.cursor)
                })
                .cloned()
                .ok_or_else(unavailable)?
        };
        let reading = grant
            .readings
            .get(&args.reading_id)
            .ok_or_else(unavailable)?;
        let mut reply = grant.request(
            json!({"type":"context_page","through_seq":reading.through,"cursor":args.cursor}),
        )?;
        let mut page = reply
            .get_mut("page")
            .map(Value::take)
            .ok_or_else(unavailable)?;
        if !page["entries"].is_array()
            || page["historical_evidence"] != true
            || page["instruction_authority"] != "none"
        {
            return Err(unavailable());
        }
        let next: Option<Cursor> =
            serde_json::from_value(page.get("next_cursor").cloned().ok_or_else(unavailable)?)
                .map_err(|_| unavailable())?;
        page["reading_id"] = json!(args.reading_id);
        page["source"] = json!(grant.source.source);
        Ok((grant.route.operation_id, grant.source, page, next))
    }
    pub(crate) fn commit_context_page<T>(
        &self,
        grant_id: Uuid,
        source: &ReceiptSource,
        args: &PageRequest,
        next: Option<Cursor>,
        audit: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        let (_, merged) = self.check_operation(
            &state,
            source.receiving_workspace,
            source.receiving_session,
            &[SourcePermission::SharedContext(source.clone())].into(),
            None,
        )?;
        let grant = state
            .context
            .get_mut(&grant_id)
            .filter(|g| g.source == *source && g.active())
            .ok_or_else(unavailable)?;
        let reading = grant
            .readings
            .get_mut(&args.reading_id)
            .filter(|r| r.next == args.cursor)
            .ok_or_else(unavailable)?;
        let result = audit()?;
        if let Some(next) = next {
            reading.next = next;
        } else if grant.expires.is_none() {
            state.context.remove(&grant_id);
        } else {
            grant.readings.remove(&args.reading_id);
        }
        state.dependencies.insert(source.receiving_session, merged);
        Ok(result)
    }
}
