use super::{
    arrange::{Company, Open, arrange},
    sources::{self, Now},
    until,
};
use crate::access::{
    MANAGE,
    model::{Member, RoleView},
};
use nabs_record_file::{Severity, task::TakenOver};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn now() -> Now {
    Now {
        today: "2026-03-10".into(),
        soon: "2026-03-12".into(),
        ahead: "2026-04-09".into(),
        at: "2026-03-10T08:00:00Z".into(),
    }
}

fn role(id: &str, predefined: bool, permissions: &[&str]) -> RoleView {
    RoleView {
        id: id.into(),
        name: id.into(),
        predefined,
        modified: false,
        permissions: permissions.iter().map(|p| (*p).to_owned()).collect(),
        new_permissions: BTreeSet::new(),
    }
}

fn member(n: u128, roles: &[&str]) -> Member {
    Member {
        subject: Uuid::from_u128(n),
        roles: roles.iter().map(|r| (*r).to_owned()).collect(),
        enabled: true,
    }
}

const CONFIRM: &str = "procurement.purchase-order.confirmation.write";

fn company(members: Vec<Member>) -> Company {
    Company {
        roles: vec![
            role(
                "administrator",
                true,
                &[MANAGE, CONFIRM, "sales.order.confirm"],
            ),
            role("purchasing", true, &[CONFIRM]),
            role("sales", true, &["sales.order.confirm"]),
        ],
        members,
    }
}

fn unconfirmed(n: u128) -> Vec<Open> {
    sources::purchase_orders(
        &[json!({
            "purchase_order_id": Uuid::from_u128(n).to_string(),
            "purchase_order_number": format!("PO-{n:08}"),
            "state": "issued",
            "supplier": {"id": Uuid::from_u128(99).to_string(), "code": "S-1", "name": "Synthetic Parts"},
            "expected_date": "2026-03-20",
            "overdue": false,
            "confirmation": null,
            "issued_at": "2026-03-01T09:00:00Z"
        })],
        &now(),
    )
}

#[test]
fn one_person_in_an_area_simply_has_everything_as_their_own() {
    let me = Uuid::from_u128(1);
    let company = company(vec![member(1, &["purchasing"]), member(2, &["sales"])]);
    let sections = arrange(
        me,
        Some(&company),
        unconfirmed(10),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert_eq!(sections.mine.len(), 1);
    assert!(!sections.mine[0].shared);
    assert!(sections.unowned.is_empty() && sections.others.is_empty());
}

#[test]
fn a_shared_area_splits_mine_open_and_taken_by_others() {
    let me = Uuid::from_u128(1);
    let company = company(vec![member(1, &["purchasing"]), member(2, &["purchasing"])]);
    let mut open = unconfirmed(10);
    open.extend(unconfirmed(11));
    open.extend(unconfirmed(12));
    let taker = |n: u128| TakenOver {
        id: Uuid::from_u128(n).to_string(),
        name: Some(format!("Person {n}")),
        at: "2026-03-10T07:00:00Z".into(),
    };
    let taken = BTreeMap::from([
        (open[0].item.id.clone(), taker(1)),
        (open[1].item.id.clone(), taker(2)),
    ]);
    let sections = arrange(me, Some(&company), open, &taken, &BTreeSet::new());
    assert_eq!(sections.mine.len(), 1);
    assert_eq!(sections.others.len(), 1);
    assert_eq!(sections.unowned.len(), 1);
    assert!(sections.unowned[0].shared);
    assert_eq!(
        sections.others[0]
            .item
            .taken_over_by
            .as_ref()
            .unwrap()
            .name
            .as_deref(),
        Some("Person 2")
    );
}

#[test]
fn an_absent_colleagues_items_are_open_in_the_area_again() {
    let me = Uuid::from_u128(1);
    let company = company(vec![
        member(1, &["purchasing"]),
        member(2, &["purchasing"]),
        member(3, &["purchasing"]),
    ]);
    let open = unconfirmed(10);
    let taken = BTreeMap::from([(
        open[0].item.id.clone(),
        TakenOver {
            id: Uuid::from_u128(2).to_string(),
            name: None,
            at: "2026-03-09T07:00:00Z".into(),
        },
    )]);
    let absent = BTreeSet::from([Uuid::from_u128(2)]);
    let sections = arrange(me, Some(&company), open, &taken, &absent);
    assert_eq!(sections.unowned.len(), 1);
    assert!(sections.unowned[0].item.taken_over_by.is_none());
    // With only one colleague left present, the area is no longer shared.
    let absent = BTreeSet::from([Uuid::from_u128(2), Uuid::from_u128(3)]);
    let sections = arrange(me, Some(&company), unconfirmed(10), &taken, &absent);
    assert_eq!(sections.mine.len(), 1);
    assert!(!sections.mine[0].shared);
}

#[test]
fn administrators_stand_in_only_where_nobody_else_works_the_area() {
    let admin = Uuid::from_u128(9);
    let staffed = company(vec![
        member(9, &["administrator"]),
        member(1, &["purchasing"]),
    ]);
    let sections = arrange(
        admin,
        Some(&staffed),
        unconfirmed(10),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert!(sections.mine.is_empty() && sections.unowned.is_empty());
    let alone = company(vec![member(9, &["administrator"]), member(2, &["sales"])]);
    let sections = arrange(
        admin,
        Some(&alone),
        unconfirmed(10),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert_eq!(sections.mine.len(), 1);
}

#[test]
fn an_own_role_with_the_permission_works_the_area() {
    let mut company = company(vec![member(1, &["purchasing"]), member(2, &["buyers"])]);
    company.roles.push(role("buyers", false, &[CONFIRM]));
    let sections = arrange(
        Uuid::from_u128(2),
        Some(&company),
        unconfirmed(10),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert_eq!(sections.unowned.len(), 1);
}

#[test]
fn without_managed_users_every_item_is_mine() {
    let sections = arrange(
        Uuid::from_u128(5),
        None,
        unconfirmed(10),
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert_eq!(sections.mine.len(), 1);
}

#[test]
fn purchase_orders_yield_confirmation_overdue_and_goods_receipt_items() {
    let order = |n: u128, due: &str, overdue: bool, confirmed: bool| {
        json!({
            "purchase_order_id": Uuid::from_u128(n).to_string(),
            "purchase_order_number": format!("PO-{n:08}"),
            "state": "issued",
            "supplier": {"name": "Synthetic Parts"},
            "expected_date": due,
            "due_date": due,
            "due_date_source": if confirmed { "confirmed" } else { "expected" },
            "overdue": overdue,
            "confirmation": if confirmed { json!({"delivery_date": due}) } else { json!(null) }
        })
    };
    let open = sources::purchase_orders(
        &[
            order(1, "2026-03-20", false, false),
            order(2, "2026-03-01", true, true),
            order(3, "2026-03-11", false, true),
            json!({"purchase_order_id": Uuid::from_u128(4).to_string(), "state": "received"}),
        ],
        &now(),
    );
    let kinds: Vec<(&str, String)> = open
        .iter()
        .map(|o| (o.item.kind.as_str(), o.item.record.number.clone().unwrap()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("purchase-order-unconfirmed", "PO-00000001".to_owned()),
            ("purchase-order-overdue", "PO-00000002".to_owned()),
            ("goods-receipt-expected", "PO-00000002".to_owned()),
            ("goods-receipt-expected", "PO-00000003".to_owned()),
        ]
    );
    assert_eq!(open[0].item.area, "purchasing");
    assert_eq!(open[2].item.area, "warehouse");
    assert_eq!(open[0].act, CONFIRM);
    assert_eq!(
        open[0].item.title.text,
        "Purchase order PO-00000001 is not confirmed by Synthetic Parts"
    );
    assert_eq!(open[0].item.title.key, "task.purchase-order-unconfirmed");
}

#[test]
fn mail_goes_to_the_role_of_its_purpose_and_a_cut_list_is_incomplete() {
    let page = json!({
        "items": [{
            "id": Uuid::from_u128(5).to_string(),
            "subject": "Request for 10 synthetic parts",
            "from": "buyer@example.test",
            "created_at": "2026-03-10T06:00:00Z",
            "work": {"state": "new", "priority": "high", "purpose": "sales", "role": "sales"}
        }, {
            "id": Uuid::from_u128(6).to_string(),
            "subject": "Price for 2 synthetic cells",
            "from": "buyer@example.test",
            "created_at": "2026-03-11T07:00:00Z",
            "work": {"state": "new", "priority": "normal", "purpose": "sales", "role": "sales"},
            "analysis": {"type": "customer_request"}
        }],
        "counts": [{"purpose": "sales", "role": "sales", "new": 3, "high": 1}]
    });
    let found = sources::mail(&page, &now()).unwrap();
    assert!(!found.complete);
    let item = &found.open[0].item;
    assert_eq!(
        (item.kind.as_str(), item.area.as_str()),
        ("mail-new", "sales")
    );
    assert_eq!(item.severity, Severity::Warning);
    assert_eq!(item.due, None);
    // A customer's request is due the day it came in, so it ranks with the day's work.
    let request = &found.open[1].item;
    assert_eq!(request.severity, Severity::Warning);
    assert_eq!(request.due.as_deref(), Some("2026-03-11"));
}

#[test]
fn a_mailbox_that_fails_for_a_while_is_a_task_for_the_administrator() {
    let mailbox = |last_success: serde_json::Value, error: serde_json::Value, enabled: bool| {
        json!({"mailboxes": [{"id": "default", "name": null, "enabled": enabled,
            "imap": {"user": "office@example.test"},
            "last_success_at": last_success, "last_error": error}]})
    };
    let scope = nabs_identity::Scope {
        tenant: Uuid::from_u128(1),
        organization: Uuid::from_u128(2),
        actor: Uuid::from_u128(3),
    };
    let at = time::OffsetDateTime::parse(&now().at, &time::format_description::well_known::Rfc3339)
        .unwrap();
    let ago = |minutes| {
        json!(
            (at - time::Duration::minutes(minutes))
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap()
        )
    };
    let open = |status| sources::mailboxes(&status, scope, &now()).unwrap().open;
    let failing = open(mailbox(ago(25), json!("connection refused"), true));
    assert_eq!(failing.len(), 1);
    let item = &failing[0].item;
    assert_eq!(
        (item.kind.as_str(), item.area.as_str()),
        ("mailbox-failing", "administrator")
    );
    assert_eq!(
        item.title.text,
        "Mail from office@example.test is not arriving"
    );
    assert_eq!(item.since.as_deref(), ago(25).as_str());
    // Never worked, a short outage, a mailbox that works and one that is switched off.
    assert_eq!(
        open(mailbox(json!(null), json!("login failed"), true)).len(),
        1
    );
    assert!(open(mailbox(ago(5), json!("connection refused"), true)).is_empty());
    assert!(open(mailbox(ago(25), json!(null), true)).is_empty());
    assert!(open(mailbox(ago(25), json!("connection refused"), false)).is_empty());
}

#[test]
fn board_cards_become_confirm_blocked_and_at_risk_items() {
    let card = |n: u128, stage: &str, severity: &str| {
        json!({
            "record": {"kind": "sales-order", "id": Uuid::from_u128(n).to_string(), "number": format!("SO-{n:08}")},
            "title": "Synthetic Customer",
            "stage": stage,
            "severity": severity,
            "reasons": if severity == "ok" { json!([]) } else {
                json!([{"severity": severity, "key": "sales-order.reason.missing-parts", "params": {"parts": "2"}, "text": "2 articles are neither in stock nor ordered"}])
            },
            "due": "2026-03-30",
            "file": ""
        })
    };
    let mut board = json!({
        "items": [card(1, "received", "ok"), card(2, "procurement", "blocked"), card(3, "shipment", "at_risk"), card(4, "shipment", "ok")],
        "truncated": false,
        "incomplete": []
    });
    let (open, complete) = sources::orders(&board, &now()).unwrap();
    assert!(complete);
    let kinds: Vec<&str> = open.iter().map(|o| o.item.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "sales-order-confirm",
            "sales-order-blocked",
            "sales-order-at-risk"
        ]
    );
    assert_eq!(open[1].item.area, "purchasing");
    assert_eq!(
        open[1].item.detail.as_ref().unwrap().key,
        "sales-order.reason.missing-parts"
    );
    // A warehouse role may not read invoices: its order tasks are complete all the same. An
    // owner that did not answer leaves them incomplete.
    board["incomplete"] = json!(["sales-invoice"]);
    assert!(sources::orders(&board, &now()).unwrap().1);
    board["incomplete"] = json!(["procurement"]);
    assert!(!sources::orders(&board, &now()).unwrap().1);
}

#[test]
fn a_blocked_order_keeps_its_date_risk_for_sales() {
    let po = Uuid::from_u128(30).to_string();
    let board = json!({"items": [{
        "record": {"kind": "sales-order", "id": Uuid::from_u128(15).to_string(), "number": "SO-00000015"},
        "title": "Synthetic Customer",
        "stage": "procurement",
        "severity": "blocked",
        "severity_since": "2026-12-01T10:00:00Z",
        "reasons": [
            {"severity": "blocked", "key": "sales-order.reason.missing-parts", "params": {"parts": "4"}, "text": "4 articles are neither in stock nor ordered"},
            {"severity": "at_risk", "key": "sales-order.reason.supply-after-due",
             "params": {"purchase_order": "PO-00000030", "supply_date": "2027-02-18", "due_date": "2027-02-15"},
             "text": "Purchase order PO-00000030 arrives 2027-02-18 after the delivery date 2027-02-15",
             "record": {"kind": "order-purchase-order", "id": po, "number": "PO-00000030"}}
        ],
        "due": "2027-02-15",
        "file": ""
    }], "truncated": false, "incomplete": []});
    let (open, _) = sources::orders(&board, &now()).unwrap();
    let found: Vec<(&str, &str, &str)> = open
        .iter()
        .map(|o| {
            let detail = o.item.detail.as_ref().unwrap();
            (
                o.item.kind.as_str(),
                o.item.area.as_str(),
                detail.key.as_str(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            (
                "sales-order-blocked",
                "purchasing",
                "sales-order.reason.missing-parts"
            ),
            (
                "sales-order-at-risk",
                "sales",
                "sales-order.reason.supply-after-due"
            )
        ]
    );
    assert_eq!(open[1].item.refs[0].number.as_deref(), Some("PO-00000030"));
    assert_eq!(open[1].item.since, None);
}

#[test]
fn a_late_assembly_part_is_one_at_risk_item_with_its_evidence() {
    let po = Uuid::from_u128(40).to_string();
    let ao = Uuid::from_u128(60).to_string();
    let card = json!({
        "record": {"kind": "sales-order", "id": Uuid::from_u128(3).to_string(), "number": "SO-00000003"},
        "title": "Synthetic Customer",
        "stage": "procurement",
        "severity": "at_risk",
        "severity_since": "2026-03-01T10:00:00Z",
        "reasons": [{
            "severity": "at_risk", "key": "sales-order.reason.assembly-after-due",
            "params": {"assembly_order": "AO-00000012", "ready_date": "2026-04-01", "due_date": "2026-03-30",
                       "part": "SPR-2005", "supply_date": "2026-03-30", "date_basis": "confirmed",
                       "purchase_order": "PO-00000007", "lead_time_days": "2"},
            "text": "Assembly order AO-00000012 is ready on 2026-04-01 after the delivery date 2026-03-30",
            "record": {"kind": "order-purchase-order", "id": po, "number": "PO-00000007"},
            "refs": [{"kind": "assembly-order", "id": ao, "number": "AO-00000012"}]
        }],
        "due": "2026-03-30",
        "file": ""
    });
    // The order shows on both boards it is read from: still one item.
    let board = json!({"items": [card.clone(), card], "truncated": false, "incomplete": []});
    let (open, _) = sources::orders(&board, &now()).unwrap();
    let mut ids: Vec<&str> = open.iter().map(|o| o.item.id.as_str()).collect();
    ids.dedup();
    assert_eq!(ids.len(), 1);
    let item = &open[0].item;
    assert_eq!(item.kind, "sales-order-at-risk");
    assert_eq!(item.area, "sales");
    assert_eq!(
        item.detail.as_ref().unwrap().key,
        "sales-order.reason.assembly-after-due"
    );
    let evidence: Vec<(&str, Option<&str>)> = item
        .refs
        .iter()
        .map(|r| (r.kind.as_str(), r.number.as_deref()))
        .collect();
    assert_eq!(
        evidence,
        [
            ("order-purchase-order", Some("PO-00000007")),
            ("assembly-order", Some("AO-00000012"))
        ]
    );
    assert_eq!(item.since.as_deref(), Some("2026-03-01T10:00:00Z"));
}

#[test]
fn quotations_invoices_and_proposals() {
    let quotation = json!({
        "id": Uuid::from_u128(7).to_string(), "status": "accepted", "quotation_number": "SQ-00000007",
        "offer": {"customer": {"name": "Synthetic Customer"}},
        "decision": {"decided_at": "2026-03-09T10:00:00Z"}
    });
    let open = sources::quotations(std::slice::from_ref(&quotation), true, &now());
    assert_eq!(open[0].item.kind, "quotation-convert");
    let mut converted = quotation;
    converted["conversion"] = json!({"order_id": Uuid::from_u128(8).to_string()});
    assert!(sources::quotations(&[converted], true, &now()).is_empty());
    let drafts = [
        json!({"id": Uuid::from_u128(9).to_string(), "status": "draft",
               "offer": {"customer": {"name": "Synthetic Customer"}, "subject": "Press line"}}),
        json!({"id": Uuid::from_u128(10).to_string(), "status": "draft",
               "offer": {"subject": "Press line"}}),
    ];
    let open = sources::quotations(&drafts, false, &now());
    let titles: Vec<_> = open.iter().map(|open| &*open.item.title.text).collect();
    assert_eq!(
        titles,
        [
            "Finish and send the quotation for Synthetic Customer",
            "Choose the customer for quotation Press line"
        ]
    );
    // The next version waits, whatever became of the one before.
    for status in ["issued", "declined", "expired"] {
        let mut revised = json!({"id": Uuid::from_u128(11).to_string(), "status": status,
            "quotation_number": "SQ-00000011", "created_at": "2026-02-01T08:00:00Z",
            "offer": {"customer": {"name": "Synthetic Customer"}, "subject": "Press line"},
            "draft": {"version": 2, "created_at": "2026-03-05T08:00:00Z"}});
        let open = sources::quotations(std::slice::from_ref(&revised), false, &now());
        assert_eq!(open.len(), 1, "{status}");
        assert_eq!(open[0].item.kind, "quotation-issue");
        assert_eq!(open[0].item.record.number.as_deref(), Some("SQ-00000011"));
        assert_eq!(open[0].item.since.as_deref(), Some("2026-03-05T08:00:00Z"));
        revised.as_object_mut().unwrap().remove("draft");
        assert!(sources::quotations(&[revised], false, &now()).is_empty());
    }
    let invoices = sources::supplier_invoices(
        &[
            json!({"id": Uuid::from_u128(1).to_string(), "status": "exception", "overdue": false, "invoice": {"number": "R-1", "seller": {"name": "Synthetic Parts"}, "due_date": "2026-03-30"}}),
            json!({"id": Uuid::from_u128(2).to_string(), "status": "approved", "overdue": false, "invoice": {"number": "R-2"}}),
        ],
        &now(),
    );
    assert_eq!(invoices.len(), 1);
    assert_eq!(invoices[0].item.due.as_deref(), Some("2026-03-30"));
    let overdue = sources::sales_invoices(
        &[
            json!({"invoice_id": Uuid::from_u128(3).to_string(), "invoice_number": "INV-3", "customer": "Synthetic Customer", "due_date": "2026-03-01", "status": "overdue"}),
        ],
        &now(),
    );
    assert_eq!(
        overdue[0].item.id,
        format!("sales-invoice-overdue:{}", Uuid::from_u128(3))
    );
    let due = sources::recurring_invoices(
        &[
            json!({"id": Uuid::from_u128(5).to_string(), "title": "Synthetic licence", "customer": {"name": "Synthetic Customer"}, "next_period": {"from": "2026-03-01", "to": "2026-03-31"}}),
        ],
        &now(),
    );
    assert_eq!(
        due[0].item.id,
        format!("recurring-invoice-due:{}", Uuid::from_u128(5))
    );
    assert_eq!(due[0].item.due.as_deref(), Some("2026-03-01"));
    assert_eq!(
        due[0].item.title.text,
        "Issue the invoice Synthetic licence for Synthetic Customer"
    );
    let proposal = sources::proposal(Uuid::from_u128(4), "Create quotation", &now());
    let sections = arrange(
        Uuid::from_u128(1),
        Some(&company(vec![member(1, &["sales"]), member(2, &["sales"])])),
        vec![proposal],
        &BTreeMap::new(),
        &BTreeSet::new(),
    );
    assert_eq!(sections.mine.len(), 1);
    assert!(!sections.mine[0].shared);
}

#[test]
fn absence_ends_on_a_real_day_not_in_the_past() {
    assert_eq!(until(None, "2026-03-10"), Ok(None));
    assert_eq!(
        until(Some("2026-03-10".into()), "2026-03-10"),
        Ok(Some("2026-03-10".into()))
    );
    assert!(until(Some("2026-03-09".into()), "2026-03-10").is_err());
    assert!(until(Some("2026-02-30".into()), "2026-01-01").is_err());
    assert!(until(Some("2026-3-1".into()), "2026-01-01").is_err());
}

#[test]
fn ready_orders_due_soon_are_shipped_and_quotations_followed_up() {
    let board = json!({
        "items": [
            {"record": {"kind": "sales-order", "id": Uuid::from_u128(5).to_string(), "number": "SO-00000005"},
             "title": "Synthetic Customer", "stage": "shipment", "severity": "ok", "reasons": [],
             "due": "2026-03-09", "file": ""},
            {"record": {"kind": "sales-order", "id": Uuid::from_u128(6).to_string(), "number": "SO-00000006"},
             "title": "Synthetic Customer", "stage": "shipment", "severity": "ok", "reasons": [],
             "due": "2026-04-30", "file": ""}
        ],
        "truncated": false,
        "incomplete": []
    });
    let (open, _) = sources::orders(&board, &now()).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].item.kind, "sales-order-ship");
    assert_eq!(open[0].item.area, "warehouse");
    // Late: the date passed.
    assert_eq!(open[0].item.severity, Severity::Warning);

    let quotation = |n: u128, status: &str, valid: &str| {
        json!({"id": Uuid::from_u128(n).to_string(), "status": status, "quotation_number": format!("SQ-{n}"),
               "valid_through": valid, "offer": {"customer": {"name": "Synthetic Customer"}}})
    };
    let open = sources::follow_ups(
        &[
            quotation(1, "issued", "2026-03-10"),
            quotation(2, "issued", "2026-04-30"),
            quotation(3, "expired", "2026-02-28"),
        ],
        &now(),
    );
    let found: Vec<(&str, Severity)> = open
        .iter()
        .map(|o| (o.item.kind.as_str(), o.item.severity))
        .collect();
    assert_eq!(
        found,
        [
            ("quotation-follow-up", Severity::Warning),
            ("quotation-follow-up", Severity::Info)
        ]
    );
}

#[test]
fn maintenance_that_comes_up_is_a_step_and_presses_once_it_is_due() {
    let unit = |due: &str| {
        json!({"instance_id": Uuid::from_u128(7).to_string(), "serial_number": "PS-2026-0002",
               "sku": "PS-200", "every_months": 12, "due_on": due})
    };
    let open = sources::maintenance(&[unit("2026-03-10"), unit("2026-04-01")], &now());
    let severities: Vec<_> = open.iter().map(|item| item.item.severity).collect();
    assert_eq!(severities, [Severity::Warning, Severity::Info]);
    let item = &open[0].item;
    assert_eq!(
        item.title.text,
        "Maintenance of PS-2026-0002 (PS-200) is due"
    );
    assert_eq!(item.record.kind, "delivered-unit");
}

#[test]
fn an_assembly_order_is_a_step_once_a_piece_can_be_built() {
    let order = |n: u128, buildable: u32, date: &str| {
        json!({"id": Uuid::from_u128(n), "assembly_order_number": format!("AO-0000000{n}"),
            "state": "open", "article_name": "Gripper", "sales_order_id": Uuid::from_u128(9),
            "sales_order_number": "SO-00000009", "buildable": buildable, "delivery_date": date,
            "created_at": "2026-03-01T08:00:00Z"})
    };
    let mut undated = order(4, 1, "");
    undated.as_object_mut().unwrap().remove("delivery_date");
    let open = sources::assemblies(
        &[
            order(1, 2, "2026-03-09"),
            order(2, 1, "2026-03-20"),
            order(3, 0, "2026-03-09"), // Waits for its parts.
            undated,
        ],
        &now(),
    );
    let shown: Vec<_> = open
        .iter()
        .map(|open| {
            let item = &open.item;
            let number = item.record.number.as_deref().unwrap_or_default();
            (number, item.due.as_deref(), item.severity)
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("AO-00000001", Some("2026-03-09"), Severity::Warning),
            ("AO-00000002", Some("2026-03-20"), Severity::Info),
            ("AO-00000004", None, Severity::Info),
        ]
    );
}
