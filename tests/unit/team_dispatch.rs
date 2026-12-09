use super::*;

fn task<'a>(id: &'a str, priority: i64, created_at: &'a str) -> TeamTaskView<'a> {
    TeamTaskView {
        id,
        status: TaskStatus::Pending,
        assignment_mode: AssignmentMode::Auto,
        queue_state: QueueState::Queued,
        priority,
        created_at,
        owner: None,
        preferred_member_id: None,
        preferred_model: None,
        blocked_by: &[],
        external_lead_assigned: false,
        revision: 7,
    }
}

fn worker<'a>(id: &'a str) -> TeamMemberView<'a> {
    TeamMemberView {
        id,
        role: MemberRole::Worker,
        status: MemberStatus::Idle,
        active_run_id: None,
        model: None,
        external_lead_assigned: false,
    }
}

fn with_dependencies<'a>(
    mut value: TeamTaskView<'a>,
    dependencies: &'a [&'a str],
) -> TeamTaskView<'a> {
    value.blocked_by = dependencies;
    value
}

#[test]
fn idle_worker_can_claim_pending_auto_queue_task() {
    let tasks = [task("task-1", 0, "2026-01-01T00:00:00Z")];
    let members = [worker("member-1")];
    let selected = next_ready_task(&tasks, &members).expect("ready task");
    assert_eq!(selected.id, "task-1");
    assert_eq!(selected.revision, 7);
    assert!(should_claim(&tasks[0], &members[0]));
}

#[test]
fn only_idle_worker_without_active_run_or_external_marker_can_claim() {
    let tasks = [task("task-1", 0, "2026-01-01T00:00:00Z")];
    for status in [
        MemberStatus::Busy,
        MemberStatus::Paused,
        MemberStatus::Stopped,
    ] {
        let mut member = worker("member-1");
        member.status = status;
        assert!(next_ready_task(&tasks, &[member]).is_none(), "{status:?}");
        assert!(!should_claim(&tasks[0], &member), "{status:?}");
    }

    let mut busy = worker("member-1");
    busy.active_run_id = Some("run-1");
    assert!(next_ready_task(&tasks, &[busy]).is_none());
    assert!(!should_claim(&tasks[0], &busy));

    let mut external = worker("member-1");
    external.external_lead_assigned = true;
    assert!(next_ready_task(&tasks, &[external]).is_none());
    assert!(!should_claim(&tasks[0], &external));

    let mut leader = worker("leader");
    leader.role = MemberRole::Leader;
    assert!(next_ready_task(&tasks, &[leader]).is_none());
    assert!(!should_claim(&tasks[0], &leader));

    let mut empty_id = worker("");
    assert!(next_ready_task(&tasks, &[empty_id]).is_none());
    empty_id.id = "member-1";
    let mut empty_task = tasks[0];
    empty_task.id = "";
    assert!(next_ready_task(&[empty_task], &[empty_id]).is_none());
    assert!(!should_claim(&empty_task, &empty_id));
}

#[test]
fn dependencies_must_exist_and_be_completed() {
    let dependency = task("task-1", 0, "2026-01-01T00:00:00Z");
    let dependent = with_dependencies(task("task-2", 0, "2026-01-01T00:00:00Z"), &["task-1"]);
    let tasks = [dependency, dependent];
    let members = [worker("member-1")];

    let selected = next_ready_task(&tasks, &members).expect("dependency is ready");
    assert_eq!(selected.id, "task-1");

    let mut completed = dependency;
    completed.status = TaskStatus::Completed;
    let tasks = [completed, dependent];
    let selected = next_ready_task(&tasks, &members).expect("dependent is ready");
    assert_eq!(selected.id, "task-2");

    for terminal in [
        TaskStatus::Pending,
        TaskStatus::InProgress,
        TaskStatus::Blocked,
        TaskStatus::Cancelled,
    ] {
        let mut dependency = dependency;
        dependency.status = terminal;
        let blocked_tasks = [dependency, dependent];
        let selected = next_ready_task(&blocked_tasks, &members);
        assert_ne!(
            selected.map(|task| task.id),
            Some("task-2"),
            "{terminal:?} must not unblock the dependent"
        );
    }

    assert!(
        next_ready_task(&[dependent], &members).is_none(),
        "missing dependency"
    );
    let self_dependent = with_dependencies(task("task-2", 0, "2026-01-01T00:00:00Z"), &["task-2"]);
    assert!(
        next_ready_task(&[self_dependent], &members).is_none(),
        "self dependency"
    );
    let empty_dependency = with_dependencies(task("task-2", 0, "2026-01-01T00:00:00Z"), &[""]);
    assert!(
        next_ready_task(&[empty_dependency], &members).is_none(),
        "empty dependency id"
    );

    let dependency = task("task-1", 0, "2026-01-01T00:00:00Z");
    let duplicate_edges = with_dependencies(
        task("task-2", 0, "2026-01-01T00:00:00Z"),
        &["task-1", "task-1"],
    );
    let mut completed = dependency;
    completed.status = TaskStatus::Completed;
    let duplicate_tasks = [completed, duplicate_edges];
    let selected = next_ready_task(&duplicate_tasks, &members)
        .expect("duplicate dependency edges are harmless");
    assert_eq!(selected.id, "task-2");
}

#[test]
fn priority_then_created_at_then_id_is_stable() {
    let members = [worker("member-1")];
    let low = task("low", 1, "2026-01-01T00:00:00Z");
    let high = task("high", 9, "2026-01-02T00:00:00Z");
    let priority_tasks = [low, high];
    let selected = next_ready_task(&priority_tasks, &members).expect("ready");
    assert_eq!(selected.id, "high");

    let older = task("older", 5, "2026-01-01T00:00:00Z");
    let newer = task("newer", 5, "2026-01-02T00:00:00Z");
    let age_tasks = [newer, older];
    let selected = next_ready_task(&age_tasks, &members).expect("ready");
    assert_eq!(selected.id, "older");

    let same_b = task("b", 5, "2026-01-01T00:00:00Z");
    let same_a = task("a", 5, "2026-01-01T00:00:00Z");
    let id_tasks = [same_b, same_a];
    let selected = next_ready_task(&id_tasks, &members).expect("ready");
    assert_eq!(selected.id, "a");

    let negative = task("negative", -3, "2026-01-01T00:00:00Z");
    let zero = task("zero", 0, "2026-01-02T00:00:00Z");
    let negative_tasks = [negative, zero];
    let selected = next_ready_task(&negative_tasks, &members).expect("ready");
    assert_eq!(selected.id, "zero");
}

#[test]
fn manual_explicit_assigned_and_non_queue_tasks_are_not_stolen() {
    let members = [worker("member-1")];
    let mut manual = task("manual", 0, "2026-01-01T00:00:00Z");
    manual.assignment_mode = AssignmentMode::Manual;
    assert!(next_ready_task(&[manual], &members).is_none());
    assert!(!should_claim(&manual, &members[0]));

    let mut owned = task("owned", 0, "2026-01-01T00:00:00Z");
    owned.owner = Some("member-1");
    assert!(next_ready_task(&[owned], &members).is_none());
    assert!(!should_claim(&owned, &members[0]));

    let mut assigned = task("assigned", 0, "2026-01-01T00:00:00Z");
    assigned.queue_state = QueueState::Assigned;
    assert!(next_ready_task(&[assigned], &members).is_none());
    assert!(!should_claim(&assigned, &members[0]));

    let mut external_task = task("external-task", 0, "2026-01-01T00:00:00Z");
    external_task.external_lead_assigned = true;
    assert!(next_ready_task(&[external_task], &members).is_none());
    assert!(!should_claim(&external_task, &members[0]));

    let mut queued = task("queued", 0, "2026-01-01T00:00:00Z");
    queued.assignment_mode = AssignmentMode::Queue;
    assert_eq!(
        next_ready_task(&[queued], &members).map(|task| task.id),
        Some("queued")
    );
    assert!(should_claim(&queued, &members[0]));
}

#[test]
fn task_lifecycle_and_queue_state_gate_eligibility() {
    let members = [worker("member-1")];
    for status in [
        TaskStatus::InProgress,
        TaskStatus::Completed,
        TaskStatus::Blocked,
        TaskStatus::Cancelled,
    ] {
        let mut value = task("task-1", 0, "2026-01-01T00:00:00Z");
        value.status = status;
        assert!(next_ready_task(&[value], &members).is_none(), "{status:?}");
        assert!(!should_claim(&value, &members[0]), "{status:?}");
    }

    for queue_state in [
        QueueState::Assigned,
        QueueState::InProgress,
        QueueState::Done,
        QueueState::Blocked,
    ] {
        let mut value = task("task-1", 0, "2026-01-01T00:00:00Z");
        value.queue_state = queue_state;
        assert!(
            next_ready_task(&[value], &members).is_none(),
            "{queue_state:?}"
        );
        assert!(!should_claim(&value, &members[0]), "{queue_state:?}");
    }
}

#[test]
fn duplicate_or_empty_task_ids_fail_closed() {
    let members = [worker("member-1")];
    let first = task("duplicate", 0, "2026-01-01T00:00:00Z");
    let second = task("duplicate", 1, "2026-01-02T00:00:00Z");
    assert!(next_ready_task(&[first, second], &members).is_none());

    let empty = with_dependencies(task("", 0, "2026-01-01T00:00:00Z"), &[]);
    assert!(next_ready_task(&[empty], &members).is_none());
}

#[test]
fn input_and_member_order_do_not_change_the_candidate() {
    let members = [worker("member-b"), worker("member-a")];
    let first = task("task-a", 3, "2026-01-01T00:00:00Z");
    let second = task("task-b", 3, "2026-01-01T00:00:00Z");
    let forward_tasks = [first, second];
    let expected = next_ready_task(&forward_tasks, &members).expect("ready").id;
    let reverse_tasks = [second, first];
    let reverse_members = [members[1], members[0]];
    let reversed = next_ready_task(&reverse_tasks, &reverse_members)
        .expect("ready")
        .id;
    assert_eq!(expected, "task-a");
    assert_eq!(reversed, expected);
}

#[test]
fn structural_should_claim_does_not_reserve_or_mutate_the_task() {
    let task = task("task-1", 2, "2026-01-01T00:00:00Z");
    let member = worker("member-1");
    let before = task;
    assert!(should_claim(&task, &member));
    assert_eq!(task, before);
    assert_eq!(task.revision, 7);
    // should_claim is structural; dependency-aware readiness is next_ready_task.
    let blocked = with_dependencies(task, &["missing"]);
    assert!(should_claim(&blocked, &member));
}

#[test]
fn no_ready_task_without_idle_worker() {
    let tasks = [task("task-1", 0, "2026-01-01T00:00:00Z")];
    assert!(next_ready_task(&tasks, &[]).is_none());
    assert!(next_ready_task(&[], &[worker("member-1")]).is_none());
    assert!(next_ready_task(&[], &[]).is_none());
}

#[test]
fn preferred_model_selects_matching_idle_worker() {
    let mut t = task("task-reason", 10, "2026-01-01T00:00:00Z");
    t.preferred_model = Some(("deepseek", "deepseek-reasoner"));
    let mut chat_worker = worker("w-chat");
    chat_worker.model = Some(("deepseek", "deepseek-chat"));
    let mut reason_worker = worker("w-reason");
    reason_worker.model = Some(("deepseek", "deepseek-reasoner"));
    let tasks = [t];
    let members = [chat_worker, reason_worker];
    let (selected, workers) = next_dispatch(&tasks, &members).expect("dispatch match");
    assert_eq!(selected.id, "task-reason");
    assert_eq!(
        workers.iter().map(|w| w.id).collect::<Vec<_>>(),
        vec!["w-reason"]
    );
}

#[test]
fn preferred_model_waits_while_matching_member_busy_without_blocking_other_tasks() {
    let mut preferred = task("task-reason", 10, "2026-01-01T00:00:00Z");
    preferred.preferred_model = Some(("deepseek", "deepseek-reasoner"));
    let general = task("task-general", 1, "2026-01-01T00:00:01Z");
    let mut busy_reason = worker("w-reason");
    busy_reason.status = MemberStatus::Busy;
    busy_reason.model = Some(("deepseek", "deepseek-reasoner"));
    let mut idle_chat = worker("w-chat");
    idle_chat.model = Some(("deepseek", "deepseek-chat"));
    let members = [busy_reason, idle_chat];

    // Only the preferred task in queue: waits for busy matching member.
    let only_preferred = [preferred];
    assert!(next_dispatch(&only_preferred, &members).is_none());

    // With another ready general task: general task dispatches to idle_chat (no HOL blocking).
    let both = [preferred, general];
    let (selected, workers) = next_dispatch(&both, &members).expect("general task");
    assert_eq!(selected.id, "task-general");
    assert_eq!(
        workers.iter().map(|w| w.id).collect::<Vec<_>>(),
        vec!["w-chat"]
    );
}

#[test]
fn preferred_model_falls_back_to_default_when_no_active_worker_has_that_model() {
    let mut t = task("task-reason", 10, "2026-01-01T00:00:00Z");
    t.preferred_model = Some(("deepseek", "deepseek-reasoner"));
    let mut stopped_reason = worker("w-reason-archived");
    stopped_reason.status = MemberStatus::Stopped;
    stopped_reason.model = Some(("deepseek", "deepseek-reasoner"));
    let mut idle_chat = worker("w-chat");
    idle_chat.model = Some(("deepseek", "deepseek-chat"));
    let tasks = [t];
    let members = [stopped_reason, idle_chat];

    let (selected, workers) = next_dispatch(&tasks, &members).expect("default fallback");
    assert_eq!(selected.id, "task-reason");
    assert_eq!(
        workers.iter().map(|w| w.id).collect::<Vec<_>>(),
        vec!["w-chat"]
    );
}

#[test]
fn preferred_member_waits_when_busy_and_falls_back_when_archived() {
    let mut t = task("task-member", 10, "2026-01-01T00:00:00Z");
    t.preferred_member_id = Some("w-alpha");
    let mut alpha = worker("w-alpha");
    alpha.status = MemberStatus::Busy;
    let beta = worker("w-beta");
    let tasks = [t];
    let busy_members = [alpha, beta];

    assert!(next_dispatch(&tasks, &busy_members).is_none());

    alpha.status = MemberStatus::Stopped;
    let archived_members = [alpha, beta];
    let (selected, workers) =
        next_dispatch(&tasks, &archived_members).expect("fallback after archive");
    assert_eq!(selected.id, "task-member");
    assert_eq!(
        workers.iter().map(|w| w.id).collect::<Vec<_>>(),
        vec!["w-beta"]
    );
}
