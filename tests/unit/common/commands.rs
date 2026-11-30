use super::*;
#[test]
fn controls_are_explicit_and_never_repair_arguments() {
    for input in ["/stop", "  /stop \n"] {
        assert_eq!(parse(input).unwrap(), Some(UserCommand::Stop));
    }
    for input in ["/compact", "  /compact \n"] {
        assert_eq!(parse(input).unwrap(), Some(UserCommand::Compact));
    }
    for input in [
        "/stop now",
        "/stop --immediate",
        "/STOP",
        "/compact now",
        "/compact --all",
        "/COMPACT",
        "/unknown",
    ] {
        assert!(parse(input).is_err());
    }
}
#[test]
fn skill_selection_is_explicit_bounded_and_control_only() {
    assert_eq!(
        parse("/skill project:review").unwrap(),
        Some(UserCommand::Skill {
            selector: Some("project:review".into())
        })
    );
    assert_eq!(
        parse("  /skill review \n").unwrap(),
        Some(UserCommand::Skill {
            selector: Some("review".into())
        })
    );
    assert_eq!(
        parse("/skill clear").unwrap(),
        Some(UserCommand::Skill { selector: None })
    );
    for input in [
        "/skill",
        "/skill project:a extra",
        "/skill /tmp/a",
        "/skill project:a\nb",
    ] {
        assert!(parse(input).is_err(), "{input:?}");
    }
    for name in ["stop", "compact"] {
        assert_eq!(
            parse(&format!("/skill {name}")).unwrap(),
            Some(UserCommand::Skill {
                selector: Some(name.into())
            })
        );
    }
}
#[test]
fn ordinary_text_and_paths_remain_ordinary() {
    for input in [
        "  text\n  ",
        "/home/user/file",
        "//comment",
        "\u{0060}/stop\u{0060}",
        "look at /stop",
        "",
        " /tmp/file with spaces ",
    ] {
        assert_eq!(parse(input).unwrap(), None);
    }
}
