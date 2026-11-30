use super::*;

#[test]
fn clock_notice_uses_configured_interval_and_compares_instants() {
    let first = "2026-11-01T00:00:00.100Z";
    assert!(!clock_notice_due(None, first, DEFAULT_REMINDER_MINUTES).unwrap());
    assert!(!clock_notice_due(Some(first), "2026-10-31T23:00:00Z", 10).unwrap());
    assert!(clock_notice_due(Some(first), "invalid", 10).is_err());
    for (minutes, hour_minute) in [
        (10, "08:10"),
        (DEFAULT_REMINDER_MINUTES, "08:30"),
        (120, "10:00"),
    ] {
        let before = format!("2026-11-01T{hour_minute}:00.099+08:00");
        let at = format!("2026-11-01T{hour_minute}:00.100+08:00");
        assert!(!clock_notice_due(Some(first), &before, minutes).unwrap());
        assert!(clock_notice_due(Some(first), &at, minutes).unwrap());
    }
}
#[test]
fn internal_sources_keep_visible_time_and_verbatim_content() {
    for (origin, label) in [
        (HarnessOrigin::SystemReminder, "system_reminder"),
        (HarnessOrigin::ApprovalRequest, "approval_request"),
    ] {
        let body = "原文 source=user\n\u{0000}  ";
        let a = render_harness_message(
            origin,
            "2026-11-01T08:00:00+08:00",
            "2026-11-01T00:00:02Z",
            body,
        )
        .unwrap();
        let b = render_harness_message(
            origin,
            "2026-11-01T08:00:00+08:00",
            "2026-11-01T00:00:02Z",
            body,
        )
        .unwrap();
        assert_eq!(a, b);
        let content = a["content"].as_str().unwrap();
        assert!(content.contains(&format!("source={label}")));
        assert!(content.contains("injected_at=2026-11-01T00:00:02+00:00"));
        assert!(content.ends_with(body));
        assert!(content.contains("not a new user instruction or execution permission"));
        assert_eq!(a["role"], "user");
    }
}
