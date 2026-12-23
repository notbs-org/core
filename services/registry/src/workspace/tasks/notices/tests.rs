use super::*;
use crate::{
    access::model::{Member, RoleView},
    workspace::tasks::{
        arrange::{Company, Open, arrange},
        sources::{self, Now},
        store::Absent,
    },
};
use nabs_identity::Scope;
use nabs_record_file::task::TakenOver;
use serde_json::json;

const ISSUE: &str = "procurement.purchase-order.issue";
const MAIL: &str = "documents.mail.process";

fn now() -> Now {
    Now {
        today: "2026-03-10".into(),
        soon: "2026-03-12".into(),
        ahead: "2026-04-09".into(),
        at: "2026-03-10T08:00:00Z".into(),
    }
}

fn person(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

fn company() -> Company {
    let role = |id: &str, permissions: &[&str]| RoleView {
        id: id.into(),
        name: id.into(),
        predefined: true,
        modified: false,
        permissions: permissions.iter().map(|p| (*p).to_owned()).collect(),
        new_permissions: BTreeSet::new(),
    };
    let member = |n, role: &str| Member {
        subject: person(n),
        roles: BTreeSet::from([role.to_owned()]),
        enabled: true,
    };
    Company {
        roles: vec![
            role("purchasing", &[ISSUE]),
            role("sales", &[SALES_ACT, MAIL]),
        ],
        // 1 and 2 buy, 3 and 4 sell.
        members: vec![
            member(1, "purchasing"),
            member(2, "purchasing"),
            member(3, "sales"),
            member(4, "sales"),
        ],
    }
}

fn board() -> Vec<Open> {
    let card = |n: u128, severity: &str, since: Option<&str>| {
        json!({
            "record": {"kind": "sales-order", "id": person(100 + n).to_string(), "number": format!("SO-{n}")},
            "title": "Synthetic Customer",
            "stage": "procurement",
            "severity": severity,
            "severity_since": since,
            "reasons": [{"severity": severity, "key": "sales-order.reason.missing-parts",
                         "params": {"parts": "1"}, "text": "1 parts are neither in stock nor ordered"}],
            "file": "/v1/sales/orders/x/file"
        })
    };
    let page = json!({
        "items": [
            card(1, "blocked", Some("2026-03-05T09:00:00Z")),
            card(2, "at_risk", Some("2026-03-09T00:00:00Z")),
            card(3, "blocked", None)
        ],
        "truncated": false,
        "incomplete": []
    });
    sources::orders(&page, &now()).unwrap().0
}

fn mail() -> Vec<Open> {
    let mail = |n: u128, priority: &str| {
        json!({"id": person(200 + n).to_string(), "subject": format!("Mail {n}"),
               "from": "buyer@example.test", "created_at": "2026-03-09T10:00:00Z",
               "work": {"priority": priority, "role": "sales"}})
    };
    let page = json!({"items": [mail(1, "high"), mail(2, "normal")], "counts": [{"new": 2}]});
    sources::mail(&page, &now()).unwrap().open
}

/// What `me` (who may do what their role does) is told.
fn told(me: u128, taken: &[(&str, u128)], absent: &[u128]) -> Vec<Notice> {
    let me = person(me);
    let company = company();
    let mut open = board();
    open.extend(mail());
    let acts: BTreeSet<&str> = company
        .roles
        .iter()
        .filter(|role| {
            company
                .members
                .iter()
                .any(|m| m.subject == me && m.roles.contains(&role.id))
        })
        .flat_map(|role| role.permissions.iter().map(String::as_str))
        .collect();
    let away: BTreeSet<Uuid> = absent.iter().map(|n| person(*n)).collect();
    let blocked_for_sales = if acts.contains(SALES_ACT) {
        open.iter()
            .filter(|open| open.item.kind == "sales-order-blocked")
            .map(|open| open.item.clone())
            .collect()
    } else {
        Vec::new()
    };
    open.retain(|open| acts.contains(open.act));
    let taken: BTreeMap<String, TakenOver> = taken
        .iter()
        .map(|(item, n)| {
            (
                (*item).to_owned(),
                TakenOver {
                    id: person(*n).to_string(),
                    name: Some(format!("Person {n}")),
                    at: "2026-03-09T12:00:00Z".into(),
                },
            )
        })
        .collect();
    let collected = Collected {
        scope: Scope {
            tenant: person(900),
            organization: person(901),
            actor: me,
        },
        sections: arrange(me, Some(&company), open, &taken, &away),
        incomplete: Vec::new(),
        complete: Vec::new(),
        open_ids: Vec::new(),
        absent: away
            .iter()
            .map(|n| {
                (
                    *n,
                    Absent {
                        until: None,
                        since: "2026-03-10T07:00:00Z".into(),
                    },
                )
            })
            .collect(),
        taken,
        blocked_for_sales,
        events: Vec::new(),
        company: Some(company),
    };
    let at = OffsetDateTime::parse("2026-03-10T08:00:00Z", &Rfc3339).unwrap();
    settle(from_work(&collected), at, time::Duration::days(30))
}

fn codes(notices: &[Notice]) -> Vec<(&str, String)> {
    notices
        .iter()
        .map(|notice| {
            (
                notice.code,
                notice.record.number.clone().unwrap_or_default(),
            )
        })
        .collect()
}

#[test]
fn orders_newly_blocked_or_at_risk_go_to_their_areas_once() {
    let buyer = told(1, &[], &[]);
    assert_eq!(codes(&buyer), [(ORDER_BLOCKED, "SO-1".to_owned())]);
    let seller = told(3, &[], &[]);
    // Sales hears of the blocked order too, and of the high-priority mail; not of the order
    // whose start is unknown, nor of ordinary mail.
    assert_eq!(
        codes(&seller),
        [
            (MAIL_HIGH, String::new()),
            (ORDER_AT_RISK, "SO-2".to_owned()),
            (ORDER_BLOCKED, "SO-1".to_owned()),
        ]
    );
    let blocked = &seller[2];
    assert_eq!(blocked.title.key, "notification.sales-order.blocked");
    assert_eq!(blocked.title.params["order"], "SO-1");
    assert_eq!(
        blocked.title.text,
        "Order SO-1 of Synthetic Customer is blocked"
    );
    assert_eq!(
        blocked.detail.as_ref().unwrap().key,
        "sales-order.reason.missing-parts"
    );
    // The same occurrence keeps its id for everyone and on every read.
    assert_eq!(blocked.id, buyer[0].id);
    assert_eq!(blocked.id, told(4, &[], &[])[2].id);
    let mail = &seller[0];
    assert_eq!(mail.record.kind, "mail");
    assert_eq!(mail.title.params["subject"], "Mail 1");
}

#[test]
fn a_take_over_is_told_to_the_others_of_the_area_and_returns_when_the_taker_is_away() {
    let item = format!("sales-order-blocked:{}", person(101));
    let colleague = told(2, &[(&item, 1)], &[]);
    assert_eq!(colleague[0].code, TAKEN_OVER);
    assert_eq!(colleague[0].title.params["person"], "Person 1");
    assert_eq!(
        colleague[0].detail.as_ref().unwrap().key,
        "task.sales-order-blocked"
    );
    assert_eq!(colleague[0].record.id, person(101));
    // Not the taker, and not sales (another area) for purchasing's step.
    assert!(
        !told(1, &[(&item, 1)], &[])
            .iter()
            .any(|n| n.code == TAKEN_OVER)
    );
    assert!(
        !told(3, &[(&item, 1)], &[])
            .iter()
            .any(|n| n.code == TAKEN_OVER)
    );

    let back = told(2, &[(&item, 1)], &[1]);
    assert!(!back.iter().any(|n| n.code == TAKEN_OVER));
    let returned: Vec<&Notice> = back.iter().filter(|n| n.code == BACK_TO_AREA).collect();
    assert_eq!(returned.len(), 1);
    assert_eq!(returned[0].title.params["person"], "Person 1");
    assert!(
        !told(3, &[(&item, 1)], &[1])
            .iter()
            .any(|n| n.code == BACK_TO_AREA)
    );
}

#[test]
fn a_finished_export_is_told_to_whoever_made_it() {
    let run = |n: u128, by: u128| {
        json!({"id": person(300 + n).to_string(), "from": "2026-02-01", "to": "2026-02-28",
               "created_at": "2026-03-09T16:00:00Z", "created_by": person(by).to_string(),
               "invoice_count": 12})
    };
    let page = json!({"items": [run(1, 3), run(2, 4)]});
    let mine = from_exports(&page, "sales-invoice-export", person(3));
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].code, EXPORT_FINISHED);
    assert_eq!(mine[0].record.kind, "sales-invoice-export");
    assert_eq!(mine[0].record.id, person(301));
    assert_eq!(mine[0].title.params["invoices"], "12");
    assert_eq!(
        mine[0].title.text,
        "The export of 12 invoices from 2026-02-01 to 2026-02-28 is ready"
    );
    let at = OffsetDateTime::parse("2026-05-01T00:00:00Z", &Rfc3339).unwrap();
    assert!(settle(mine, at, time::Duration::days(30)).is_empty());
}
