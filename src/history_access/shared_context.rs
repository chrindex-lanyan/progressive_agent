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
    pub(super) consumer: Uuid,
    source: Source,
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
        call: Uuid,
        consumer: Uuid,
        source: Source,
        route: ManagedTextRoute,
        choice: (Lifetime, Option<DateTime<Utc>>),
    ) -> Result<(), RpcError> {
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        let approval = route.operation_id;
        let (lifetime, expires) = choice;
        if !source.valid()
            || consumer.is_nil()
            || state.fences.contains_key(&consumer)
            || self.workbench_route.get() != Some(&route.workspace_id)
            || route.workspace_id == source.source_workspace_id
            || (lifetime == Lifetime::TenMinutes) != expires.is_some()
            || expires
                .is_some_and(|t| t <= Utc::now() || t > Utc::now() + chrono::Duration::minutes(10))
        {
            return Err(unavailable());
        }
        if let Some(previous) = state.context.get(&approval) {
            return if previous.creator == creator
                && previous.consumer == consumer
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
                consumer,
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
    pub(crate) fn stop_context_readings(&self, consumer: Uuid) {
        if let Ok(mut state) = self.state.lock() {
            state.context.retain(|_, g| {
                if g.consumer != consumer {
                    return true;
                }
                g.readings.clear();
                g.expires.is_some() && g.active()
            });
        }
    }
    pub(crate) fn revoke_context(&self, creator: Uuid, id: Uuid) {
        if let Ok(mut state) = self.state.lock()
            && state.context.get(&id).is_some_and(|g| g.creator == creator)
        {
            state.context.remove(&id);
        }
    }
    pub(crate) fn context_grant(&self, session: Uuid, source: Source, call: Uuid) -> Option<Uuid> {
        let mut state = self.state.lock().ok()?;
        state.context.retain(|_, g| g.active());
        if state.fences.contains_key(&session) {
            return None;
        }
        state
            .context
            .iter()
            .find(|(_, g)| g.consumer == session && g.source == source && g.can_open(call))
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
            .filter(|g| g.consumer == session && g.can_open(call))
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
            json!({"reading_id":call,"source":grant.source,"through_seq":through,"cursor":Cursor::default()}),
        )
    }
    pub(crate) fn context_page(
        &self,
        session: Uuid,
        args: &PageRequest,
        check: impl FnOnce() -> Result<(), RpcError>,
    ) -> Result<Value, RpcError> {
        let (route, source, through) = {
            let state = self.state.lock().map_err(|_| unavailable())?;
            if state.fences.contains_key(&session) {
                return Err(unavailable());
            }
            state
                .context
                .values()
                .filter(|g| g.active() && g.consumer == session)
                .find_map(|g| {
                    g.readings
                        .get(&args.reading_id)
                        .filter(|r| r.next == args.cursor)
                        .map(|r| (g.route.clone(), g.source, r.through.clone()))
                })
                .ok_or_else(unavailable)?
        };
        let response = (|| {
            let mut reply = route.supervisor(
                "workbench.worker.context",
                "action",
                json!({"type":"context_page","through_seq":through,"cursor":args.cursor}),
            )?;
            let page = reply
                .get_mut("page")
                .map(Value::take)
                .ok_or_else(unavailable)?;
            let next: Option<Cursor> =
                serde_json::from_value(page.get("next_cursor").cloned().ok_or_else(unavailable)?)
                    .map_err(|_| unavailable())?;
            check()?;
            Ok::<_, RpcError>((page, next))
        })();
        let mut state = self.state.lock().map_err(|_| unavailable())?;
        if state.fences.contains_key(&session) {
            return Err(unavailable());
        }
        let grant = state
            .context
            .get_mut(&route.operation_id)
            .filter(|g| g.consumer == session && g.active())
            .ok_or_else(unavailable)?;
        let reading = grant
            .readings
            .get_mut(&args.reading_id)
            .filter(|r| r.next == args.cursor)
            .ok_or_else(unavailable)?;
        let (mut page, next) = match response {
            Ok(result) => result,
            Err(error) => {
                // The host may already have emitted the last page. A lost response or a stopped
                // reader releases this one-shot authorization so a later request can start anew.
                if grant.expires.is_none() {
                    state.context.remove(&route.operation_id);
                }
                return Err(error);
            }
        };
        if let Some(next) = next {
            reading.next = next;
        } else if grant.expires.is_none() {
            state.context.remove(&route.operation_id);
        } else {
            grant.readings.remove(&args.reading_id);
        }
        page["reading_id"] = json!(args.reading_id);
        page["grant_id"] = json!(route.operation_id);
        page["source"] = json!(source);
        Ok(page)
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/unit/shared_conversation.rs"]
mod tests;
