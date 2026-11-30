use super::*;

#[test]
fn evidence_removal_invalidates_distinct_neighbors_and_old_proposals_without_deleting_edges() {
    let f = fixture();
    let category = f.category("Evidence endpoint revisions", None).0;
    let owner = f.item(category, "Owner", "owner body", "active").0;
    let a = f.item(category, "A", "alpha", "active").0;
    let b = f.item(category, "B", "draft beta", "draft").0;
    let untouched = f.item(category, "Untouched", "no reference", "active").0;
    let removed = evidence_id(&add_evidence(&f, owner, "manual", "source", "remove", None));
    let kept = evidence_id(&add_evidence(&f, owner, "manual", "keep", "keep", None));
    for (from, to, kind, refs) in [
        (owner, a, "association", vec![removed, kept]),
        (a, owner, "evolution", vec![removed]),
        (owner, b, "dependency", vec![removed]),
        (owner, untouched, "association", vec![kept]),
    ] {
        add_relation(&f, from, to, kind, "forward", "p", "s", 0.5, &refs);
    }
    let av = item_revision(&f, a);
    let bv = item_revision(&f, b);
    let ov = item_revision(&f, owner);
    let original = f.ok("kb.item.get", json!({"id":untouched}));
    let pending=f.ok("kb.proposal.create",json!({"target_item_id":a,"base_revision":av,"candidate":{"body":"old proposal"},"reason":"before reference removal"}));
    f.ok(
        "kb.evidence.remove",
        json!({"evidence_id":removed,"expected_revision":ov}),
    );
    assert_eq!(item_revision(&f, owner), ov + 1);
    for (id, revision, count) in [(a, av, 2), (b, bv, 1)] {
        let detail = f.ok("kb.item.get", json!({"id":id}));
        assert_eq!(detail["item"]["revision"], revision + 1);
        assert_eq!(
            detail["item"]["revisions"][0]["change_summary"],
            "relation.evidence_removed"
        );
        assert_eq!(
            detail["item"]["revisions"][0]["changed"],
            json!({"source_item_id":owner,"removed_references":count})
        );
        assert!(
            detail["item"]["relations"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| !r["evidence_ids"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(removed)))
        );
    }
    assert_eq!(f.ok("kb.item.get", json!({"id":untouched})), original);
    assert_eq!(
        f.ok("kb.observe.summary", json!({}))["counts"]["relations"],
        4
    );
    assert_eq!(
        static_code(&f.err(
            "kb.proposal.approve",
            json!({"proposal_id":pending["proposal"]["id"],"expected_revision":1})
        )),
        "kb_proposal_base_mismatch"
    );
}

#[test]
fn evidence_removal_proposal_unions_incoming_and_changed_outgoing_endpoints_once() {
    let f = fixture();
    let category = f.category("Evidence and relation replacement", None).0;
    let owner = f.item(category, "Owner", "owner", "active").0;
    let a = f.item(category, "A", "a", "active").0;
    let b = f.item(category, "B", "b", "active").0;
    let first = evidence_id(&add_evidence(&f, owner, "manual", "first", "one", None));
    let second = evidence_id(&add_evidence(&f, owner, "manual", "second", "two", None));
    let outgoing = add_relation(
        &f,
        owner,
        a,
        "association",
        "forward",
        "old",
        "s",
        0.5,
        &[first, second],
    );
    add_relation(
        &f,
        a,
        owner,
        "evolution",
        "reverse",
        "p",
        "s",
        0.5,
        &[first],
    );
    add_relation(
        &f,
        b,
        owner,
        "association",
        "bidirectional",
        "p",
        "s",
        0.5,
        &[second],
    );
    let av = item_revision(&f, a);
    let bv = item_revision(&f, b);
    let ov = item_revision(&f, owner);
    let proposal=f.ok("kb.proposal.create",json!({"target_item_id":owner,"base_revision":ov,"reason":"remove sources and correct relation","candidate":{
        "evidence":[],"relations":[{"id":outgoing["relation"]["id"],"to_item_id":a,"relation_type":"association","direction":"forward","process_note":"new","structure_note":"s","confidence":0.5,"evidence_ids":[]}],
        "relation_endpoint_revisions":endpoint_revisions(&f,owner,&[])
    }}));
    let args = json!({"proposal_id":proposal["proposal"]["id"],"expected_revision":1});
    let approved = f.ok("kb.proposal.approve", args.clone());
    assert_eq!(approved["item"]["revision"], ov + 1);
    for (id, rev, refs) in [(a, av, 3), (b, bv, 1)] {
        let detail = f.ok("kb.item.get", json!({"id":id}));
        assert_eq!(detail["item"]["revision"], rev + 1);
        assert_eq!(
            detail["item"]["revisions"][0]["changed"]["relation_evidence_removed"],
            json!({"source_item_id":owner,"removed_references":refs})
        );
    }
    let a_after = f.ok("kb.item.get", json!({"id":a}));
    let b_after = f.ok("kb.item.get", json!({"id":b}));
    assert_eq!(f.ok("kb.proposal.approve", args), approved);
    assert_eq!(f.ok("kb.item.get", json!({"id":a})), a_after);
    assert_eq!(f.ok("kb.item.get", json!({"id":b})), b_after);
    assert_eq!(
        f.ok("kb.observe.summary", json!({}))["counts"]["relations"],
        3
    );
}

#[test]
fn evidence_removal_refuses_stale_or_archived_owner_and_unreferenced_evidence_leaves_neighbors() {
    let f = fixture();
    let category = f.category("Evidence denial", None).0;
    let owner = f.item(category, "Owner", "owner", "active").0;
    let neighbor = f.item(category, "Neighbor", "keep", "active").0;
    let evidence = evidence_id(&add_evidence(
        &f,
        owner,
        "manual",
        "independent",
        "quote",
        None,
    ));
    add_relation(
        &f,
        owner,
        neighbor,
        "association",
        "forward",
        "p",
        "s",
        0.5,
        &[],
    );
    let original = f.ok("kb.item.get", json!({"id":neighbor}));
    let own = f.ok("kb.item.get", json!({"id":owner}));
    let revision = item_revision(&f, owner);
    assert_eq!(
        static_code(&f.err(
            "kb.evidence.remove",
            json!({"evidence_id":evidence,"expected_revision":revision-1})
        )),
        "kb_revision_mismatch"
    );
    f.storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, true)
        .unwrap();
    assert_eq!(
        static_code(&f.err(
            "kb.evidence.remove",
            json!({"evidence_id":evidence,"expected_revision":revision})
        )),
        "kb_scope_archived"
    );
    assert_eq!(f.ok("kb.item.get", json!({"id":owner})), own);
    f.storage
        .lock()
        .unwrap()
        .kb_test_set_archived(KbScope::Workspace, false)
        .unwrap();
    f.ok(
        "kb.evidence.remove",
        json!({"evidence_id":evidence,"expected_revision":revision}),
    );
    assert_eq!(f.ok("kb.item.get", json!({"id":neighbor})), original);
}

#[test]
fn evidence_removal_large_proposal_batches_keep_one_neighbor_revision() {
    let f = fixture();
    let category = f.category("Batched evidence links", None).0;
    let owner = f.item(category, "Owner", "owner", "active").0;
    let neighbor = f.item(category, "Neighbor", "neighbor", "active").0;
    let mut evidence = Vec::new();
    for n in 0..129 {
        evidence.push(evidence_id(&add_evidence(
            &f,
            owner,
            "manual",
            &format!("e{n}"),
            "quote",
            None,
        )));
    }
    add_relation(
        &f,
        neighbor,
        owner,
        "association",
        "forward",
        "p",
        "s",
        0.5,
        &evidence,
    );
    let before = item_revision(&f, neighbor);
    let proposal=f.ok("kb.proposal.create",json!({"target_item_id":owner,"base_revision":item_revision(&f,owner),"candidate":{"evidence":[]},"reason":"remove every linked source"}));
    f.ok(
        "kb.proposal.approve",
        json!({"proposal_id":proposal["proposal"]["id"],"expected_revision":1}),
    );
    let detail = f.ok("kb.item.get", json!({"id":neighbor}));
    assert_eq!(detail["item"]["revision"], before + 1);
    assert_eq!(
        detail["item"]["revisions"][0]["changed"]["relation_evidence_removed"],
        json!({"source_item_id":owner,"removed_references":129})
    );
    assert!(
        detail["item"]["relations"][0]["evidence_ids"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}
