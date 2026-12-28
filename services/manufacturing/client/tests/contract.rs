use nabs_manufacturing::*;
use nabs_owner_http::{Request as HttpRequest, ResponseMetadata, ResponseWithMetadata};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    convert::Infallible,
    future::{Future, Ready, ready},
    pin::pin,
    task::{Context, Poll, Waker},
};

const FIXTURE: &str = include_str!("fixtures/manufacturing-bom-structure.json");

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).unwrap()
}

fn scope(fixture: &Value) -> Scope {
    Scope {
        tenant_id: fixture["headers"]["X-Nabs-Tenant"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
        organization_id: fixture["headers"]["X-Nabs-Organization"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap(),
    }
}

fn exchange(name: &str) -> Client<impl FnMut(Scope, Request) -> Result<Response, Infallible>> {
    let fixture = fixture();
    let scope = scope(&fixture);
    let case = fixture["exchanges"][name].clone();
    let mut sent = false;
    Client::new(scope, move |actual_scope: Scope, request| {
        assert!(!sent, "the adapter must only be invoked once");
        sent = true;
        assert_eq!(actual_scope, scope);
        for (header, value) in actual_scope.headers() {
            assert_eq!(fixture["headers"][header], value);
        }
        assert_eq!(serde_json::to_value(request).unwrap(), case["request"]);
        Ok(fixture_response(&case))
    })
}

fn fixture_response(case: &Value) -> Response {
    Response {
        status: serde_json::from_value(case["status"].clone()).unwrap(),
        location: None,
        body: case
            .get("response")
            .map_or_else(Vec::new, |response| serde_json::to_vec(response).unwrap()),
    }
}

fn with_json(response: Response) -> ResponseWithMetadata {
    ResponseWithMetadata {
        response,
        metadata: ResponseMetadata {
            content_type: vec![b"application/json".to_vec()],
            ..ResponseMetadata::default()
        },
    }
}

type AsyncFixtureReply = Ready<Result<ResponseWithMetadata, Infallible>>;

fn async_exchange(
    name: &str,
) -> AsyncClient<impl Fn(Scope, HttpRequest, usize) -> AsyncFixtureReply> {
    AsyncClient::with_transport(AsyncScopedTransport::new(
        scope(&fixture()),
        fixture_adapter(name),
    ))
}

fn fixture_adapter<M: serde::Serialize>(
    name: &str,
) -> impl Fn(Scope, HttpRequest<M>, usize) -> AsyncFixtureReply + use<M> {
    let fixture = fixture();
    let scope = scope(&fixture);
    let case = fixture["exchanges"][name].clone();
    let sent = Cell::new(false);
    move |actual_scope: Scope, request, max_bytes| {
        assert!(!sent.replace(true), "one exchange per operation");
        assert_eq!(max_bytes, MAX_RESPONSE_BYTES);
        assert_eq!(actual_scope, scope);
        for (header, value) in actual_scope.headers() {
            assert_eq!(fixture["headers"][header], value);
        }
        assert_eq!(serde_json::to_value(request).unwrap(), case["request"]);
        let response = fixture_response(&case);
        ready(Ok(if response.status == 204 {
            ResponseWithMetadata {
                response,
                metadata: ResponseMetadata::default(),
            }
        } else {
            with_json(response)
        }))
    }
}

fn complete<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("the in-memory fixture must complete without I/O"),
    }
}

fn version(value: u64) -> VersionToken {
    VersionToken {
        expected_version: value.try_into().unwrap(),
    }
}

#[test]
fn directory_round_trips_all_cursor_keys_and_detail_keeps_history() {
    let query = DirectoryQuery {
        q: Some("MACHINE".into()),
        revision: Some("A".into()),
        status: Some(StatusFilter::Released),
        as_of: Some("2026-12-12".into()),
        sort: Some(DirectorySort::Name),
        order: Some(SortOrder::Asc),
        limit: Some(1),
        ..DirectoryQuery::default()
    };
    let first = exchange("directory").directory(&query, None).unwrap();
    assert_eq!(first.items[0].usage, BomUsage::TopLevel);
    assert_eq!(first.items[0].summary.effective, Some(true));
    let last = exchange("directory_next")
        .directory(&query, first.next_after.as_ref())
        .unwrap();
    assert!(last.next_after.is_none());
    assert_eq!(last.items[0].summary.source, BomSource::Seeded);
    assert_eq!(last.items[0].summary.version, 0);

    let detail = exchange("detail")
        .detail("MACHINE-A", "A", Some(DetailInclude::ArticleStatus))
        .unwrap();
    assert_eq!(detail.article_status, Some(ArticleStatus::Unavailable));
    assert_eq!(detail.lines[0].kind, LineKind::Assembly);
    assert_eq!(detail.lines[0].revision.as_deref(), Some("A"));
    let history = detail.revisions.unwrap();
    assert_eq!(history[1].revision, "B");
    assert_eq!(history[1].version, 0);

    // The pinned owner uses `included` when Master Data answers.
    let mut body = fixture()["exchanges"]["detail"]["response"].clone();
    body["article_status"] = json!("included");
    body["lines"][0]["article"] = json!({
        "lifecycle": "phase_out", "new_document_use": "discouraged", "replacement_count": 1
    });
    let detail: BomDetail = serde_json::from_value(body).unwrap();
    assert_eq!(detail.article_status, Some(ArticleStatus::Included));
    let facts = detail.lines[0].article.as_ref().unwrap();
    assert_eq!(facts.new_document_use, NewDocumentUse::Discouraged);
}

#[test]
fn authoring_versions_and_patch_presence_match_the_owner() {
    let mut command = CreateDraft {
        sku: "KIT".into(),
        revision: "B".into(),
        start: DraftStart::BasedOn {
            based_on: "A".into(),
        },
        valid_from: Some("2026-12-01".into()),
        valid_to: None,
        note: Some("Copied from A".into()),
    };
    let created = exchange("create").create_draft(&command).unwrap();
    assert_eq!(created.based_on_revision.as_deref(), Some("A"));
    assert!(created.revisions.is_none());

    command.start = DraftStart::Empty {};
    let empty = serde_json::to_value(&command).unwrap();
    assert!(empty.get("based_on").is_none() && empty.get("lines").is_none());
    command.start = DraftStart::Lines {
        lines: vec![ComponentPin {
            requirement: None,
            sku: "CLIP".into(),
            revision: None,
            pieces: Some(4.try_into().unwrap()),
            quantity: None,
        }],
    };
    let initial_lines = serde_json::to_value(&command).unwrap();
    assert_eq!(
        initial_lines["lines"],
        json!([{"sku": "CLIP", "pieces": 4}])
    );
    assert!(initial_lines.get("based_on").is_none());

    let patched = exchange("patch")
        .update_properties(
            "KIT",
            "B",
            &DraftProperties {
                expected_version: version(created.summary.version).expected_version,
                valid_from: PropertyChange::Keep,
                valid_to: PropertyChange::Set("2026-12-31".into()),
                note: PropertyChange::Clear,
            },
        )
        .unwrap();
    assert_eq!(patched.summary.valid_from.as_deref(), Some("2026-12-01"));
    assert!(patched.note.is_none());
    let line = LineChange {
        requirement: None,
        expected_version: version(patched.summary.version).expected_version,
        pieces: Some(6.try_into().unwrap()),
        quantity: None,
        revision: None,
        unit: Some(Unit::Each),
    };
    let edited = exchange("set_line")
        .set_line("KIT", "B", "CLIP", &line)
        .unwrap();
    assert_eq!(edited.lines[0].pieces.unwrap().get(), 6);
    assert_eq!(edited.lines[0].kind, LineKind::Component);
    assert!(edited.lines[0].revision.is_none());
    assert!(matches!(
        exchange("stale_line").set_line("KIT", "B", "CLIP", &line),
        Err(Error::Conflict(Some(Problem {
            code: ProblemCode::StaleRevision,
            ..
        })))
    ));

    let checked = exchange("validate").validate_draft("KIT", "B").unwrap();
    assert!(checked.valid);
    assert_eq!(checked.version.get(), edited.summary.version);
    assert_eq!(
        checked.gross_requirement_for_1000.unwrap().materials[0]
            .quantity
            .units(),
        6000
    );
    let release_token = VersionToken {
        expected_version: checked.version,
    };
    let released = exchange("release")
        .release("KIT", "B", release_token)
        .unwrap();
    assert_eq!(released.summary.status, BomStatus::Released);
    assert_eq!(released.summary.version, 4);

    let removed = exchange("remove_line")
        .remove_line("KIT", "C", "CLIP", version(1))
        .unwrap();
    assert!(removed.lines.is_empty());
    let next = version(removed.summary.version);
    let Err(Error::Rejected(Some(problem))) = exchange("release_blocked").release("KIT", "C", next)
    else {
        panic!("expected the pinned owner's release_blocked response");
    };
    assert_eq!(problem.code, ProblemCode::ReleaseBlocked);
    assert_eq!(problem.issues[0].severity, Severity::Error);
    assert_eq!(problem.issues[0].code, ProblemCode::NoLines);
    exchange("discard").discard_draft("KIT", "C", next).unwrap();
}

#[test]
fn async_authoring_uses_the_same_pinned_exchanges() {
    let exchange = |name| {
        AsyncClient::with_transport(AsyncScopedTransport::with_requests(
            scope(&fixture()),
            fixture_adapter(name),
        ))
    };
    let created = complete(exchange("create").create_draft(&CreateDraft {
        sku: "KIT".into(),
        revision: "B".into(),
        start: DraftStart::BasedOn {
            based_on: "A".into(),
        },
        valid_from: Some("2026-12-01".into()),
        valid_to: None,
        note: Some("Copied from A".into()),
    }))
    .unwrap();
    assert_eq!(created.based_on_revision.as_deref(), Some("A"));
    let patched = complete(exchange("patch").update_properties(
        "KIT",
        "B",
        &DraftProperties {
            expected_version: version(created.summary.version).expected_version,
            valid_from: PropertyChange::Keep,
            valid_to: PropertyChange::Set("2026-12-31".into()),
            note: PropertyChange::Clear,
        },
    ))
    .unwrap();
    let change = LineChange {
        requirement: None,
        expected_version: version(patched.summary.version).expected_version,
        pieces: Some(6.try_into().unwrap()),
        quantity: None,
        revision: None,
        unit: Some(Unit::Each),
    };
    let edited = complete(exchange("set_line").set_line("KIT", "B", "CLIP", &change)).unwrap();
    assert_eq!(edited.lines[0].pieces.unwrap().get(), 6);
    assert!(matches!(
        complete(exchange("stale_line").set_line("KIT", "B", "CLIP", &change)),
        Err(Error::Conflict(Some(Problem {
            code: ProblemCode::StaleRevision,
            ..
        })))
    ));

    let report = complete(exchange("validate").validate_draft("KIT", "B")).unwrap();
    assert!(report.valid);
    assert_eq!(report.version.get(), edited.summary.version);
    let released = complete(exchange("release").release(
        "KIT",
        "B",
        VersionToken {
            expected_version: report.version,
        },
    ))
    .unwrap();
    assert_eq!(released.summary.status, BomStatus::Released);

    let removed =
        complete(exchange("remove_line").remove_line("KIT", "C", "CLIP", version(1))).unwrap();
    assert!(removed.lines.is_empty());
    let next = version(removed.summary.version);
    let Err(Error::Rejected(Some(problem))) =
        complete(exchange("release_blocked").release("KIT", "C", next))
    else {
        panic!("expected structured release rejection");
    };
    assert_eq!(problem.code, ProblemCode::ReleaseBlocked);
    assert_eq!(problem.issues[0].code, ProblemCode::NoLines);
    complete(exchange("discard").discard_draft("KIT", "C", next)).unwrap();
}

#[test]
fn async_authoring_does_not_retry_or_infer_success_from_unusable_replies() {
    let fixture = fixture();
    let scope = scope(&fixture);
    let case = &fixture["exchanges"]["release"];
    let sent = Cell::new(0);
    let release = |result: Cell<Option<Result<ResponseWithMetadata, &'static str>>>| {
        let transport = AsyncScopedTransport::with_requests(scope, |_, _, _| {
            sent.set(sent.get() + 1);
            ready(result.take().unwrap())
        });
        complete(AsyncClient::with_transport(transport).release("KIT", "B", version(3)))
    };
    assert!(matches!(
        release(Cell::new(Some(Err("lost reply")))),
        Err(Error::Transport(_))
    ));

    let mut invalid = with_json(fixture_response(case));
    invalid
        .metadata
        .content_type
        .push(b"application/json".to_vec());
    assert!(matches!(
        release(Cell::new(Some(Ok(invalid)))),
        Err(Error::InvalidResponse)
    ));

    for (field, invalid) in [
        ("sku", json!("OTHER")),
        ("version", json!(3)),
        ("status", json!("draft")),
    ] {
        let mut malformed = case.clone();
        malformed["response"][field] = invalid;
        let reply = with_json(fixture_response(&malformed));
        assert!(matches!(
            release(Cell::new(Some(Ok(reply)))),
            Err(Error::InvalidResponse)
        ));
    }
    assert_eq!(sent.get(), 5);
}

#[test]
fn exact_nested_explosion_and_ambiguous_revision_evidence() {
    let result = exchange("explode")
        .explode(&ExplosionQuery {
            sku: "MACHINE-A".into(),
            revision: Some("A".into()),
            quantity: Some(WholeEa::new(10.try_into().unwrap())),
            view: Some(ExplosionView::Full),
            as_of: None,
        })
        .unwrap();
    assert_eq!(result.basis, ExplosionBasis::Gross);
    let tree = result.tree.unwrap();
    let drive = &tree[0];
    assert_eq!(drive.revision.as_deref(), Some("A"));
    assert_eq!(drive.pieces_per_parent.unwrap().get(), 2);
    assert_eq!(drive.children[1].quantity.units(), 160);
    assert_eq!(result.materials.unwrap()[1].quantity.units(), 360);

    let mut summary_only = fixture()["exchanges"]["explode"]["response"].clone();
    summary_only.as_object_mut().unwrap().remove("tree");
    let summary: Explosion = serde_json::from_value(summary_only).unwrap();
    assert!(summary.tree.is_none());
    assert_eq!(summary.materials.unwrap()[0].quantity.units(), 20);

    let Err(Error::Conflict(Some(problem))) = exchange("ambiguous").explode(&ExplosionQuery {
        sku: "MACHINE-A".into(),
        revision: None,
        quantity: None,
        view: None,
        as_of: None,
    }) else {
        panic!("expected both applicable revisions from the owner");
    };
    assert_eq!(problem.code, ProblemCode::AmbiguousRevision);
    assert_eq!(
        problem
            .issues
            .iter()
            .filter_map(|issue| issue.revision.as_deref())
            .collect::<Vec<_>>(),
        ["A", "B"]
    );

    let exact = serde_json::from_str::<WholeEa>(r#""18446744073709551615""#).unwrap();
    assert_eq!(exact.get(), u64::MAX);
    assert_eq!(serde_json::to_value(exact).unwrap(), u64::MAX.to_string());
    for rejected in [
        r#""18446744073709551616""#,
        r#""0""#,
        r#""01""#,
        r#""1.5""#,
        r#""1\n""#,
        "1",
        "null",
    ] {
        assert!(
            serde_json::from_str::<WholeEa>(rejected).is_err(),
            "{rejected}"
        );
    }
    assert!(serde_json::from_value::<Unit>(json!("KG")).is_err());
    assert_eq!(
        serde_json::from_value::<ProblemCode>(json!("future_owner_code")).unwrap(),
        ProblemCode::Other("future_owner_code".into())
    );
}

#[test]
fn where_used_cursor_and_completeness_are_independent() {
    let mut query = WhereUsedQuery {
        mode: Some(WhereUsedMode::Paths),
        limit: Some(1),
        ..WhereUsedQuery::default()
    };
    let page = exchange("paths").where_used("SCREW-M8", &query).unwrap();
    assert!(page.complete && page.next_after.is_some());
    let WhereUsedItem::Path {
        steps,
        quantity_per_top_level_piece,
        ..
    } = &page.items[0]
    else {
        panic!("expected a path item");
    };
    assert_eq!(steps[1].assembly.identifier, "DRIVE/A");
    assert_eq!(steps[1].pieces.unwrap().get(), 8);
    assert_eq!(quantity_per_top_level_piece.units(), 16);
    query.after = page.next_after;
    let next = exchange("paths_next")
        .where_used("SCREW-M8", &query)
        .unwrap();
    assert_eq!(next.next_after.as_deref(), Some("MACHINE-A/A>FRAME/A"));

    let direct = exchange("direct")
        .where_used(
            "DRIVE",
            &WhereUsedQuery {
                revision: Some("A".into()),
                mode: Some(WhereUsedMode::Direct),
                as_of: Some("2026-12-12".into()),
                ..WhereUsedQuery::default()
            },
        )
        .unwrap();
    assert_eq!(direct.component, "DRIVE/A");
    assert!(
        matches!(&direct.items[0], WhereUsedItem::Direct { parent, pieces, .. }
        if parent.identifier == "MACHINE-A/A" && pieces.is_some_and(|pieces| pieces.get() == 2))
    );
    let partial = exchange("top_level_incomplete")
        .where_used(
            "SCREW-M8",
            &WhereUsedQuery {
                mode: Some(WhereUsedMode::TopLevel),
                ..WhereUsedQuery::default()
            },
        )
        .unwrap();
    assert!(!partial.complete && partial.next_after.is_none());
    assert_eq!(partial.incomplete_reason.as_deref(), Some("document_limit"));
    assert!(matches!(
        &partial.items[0],
        WhereUsedItem::TopLevel { path_count: 3, .. }
    ));

    let mut malformed = fixture()["exchanges"]["top_level_incomplete"]["response"].clone();
    malformed.as_object_mut().unwrap().remove("next_after");
    assert!(serde_json::from_value::<WhereUsedPage>(malformed).is_err());
}

#[test]
fn where_used_rejects_malformed_completeness_and_oversized_responses() {
    let fixture = fixture();
    let correct = &fixture["exchanges"]["paths"]["response"];
    let query = WhereUsedQuery {
        limit: Some(1),
        ..WhereUsedQuery::default()
    };
    for (field, invalid) in [
        ("complete", json!(false)),
        ("next_after", json!("not-the-final-position")),
        ("as_of", json!("2026-01-01")),
    ] {
        let mut malformed = correct.clone();
        malformed[field] = invalid;
        let mut client = Client::new(scope(&fixture), |_, _| {
            Ok::<_, Infallible>(Response {
                status: 200,
                location: None,
                body: serde_json::to_vec(&malformed).unwrap(),
            })
        });
        assert!(
            matches!(
                client.where_used("SCREW-M8", &query),
                Err(Error::InvalidResponse)
            ),
            "{field}"
        );
    }

    let mut client = Client::new(scope(&fixture), |_, _| {
        Ok::<_, Infallible>(Response {
            status: 200,
            location: None,
            body: vec![b' '; nabs_manufacturing::MAX_RESPONSE_BYTES + 1],
        })
    });
    assert!(matches!(
        client.where_used("SCREW-M8", &query),
        Err(Error::ResponseTooLarge)
    ));
}

#[test]
fn scoped_denials_invalid_paths_and_uncertain_writes_are_explicit() {
    let scope = scope(&fixture());
    let no_send =
        |_, _| -> Result<Response, Infallible> { panic!("invalid input reached adapter") };
    let mut denied = Client::new(
        Scope {
            organization_id: Default::default(),
            ..scope
        },
        no_send,
    );
    assert!(matches!(
        denied.detail("KIT", "B", None),
        Err(Error::InvalidInput(InputError::Scope))
    ));
    let mut client = Client::new(scope, no_send);
    for revision in ["..", "%2e", "v/1", "A?B", "A#B"] {
        assert!(matches!(
            client.detail("KIT", revision, None),
            Err(Error::InvalidInput(InputError::Revision))
        ));
    }
    assert!(matches!(
        client.remove_line("KIT", "B", "CLIP/OTHER", version(1)),
        Err(Error::InvalidInput(InputError::Sku))
    ));

    for status in [401, 403, 404, 503, 201] {
        let mut transport = ScopedTransport::with_requests(scope, |actual, _| {
            assert_eq!(actual, scope);
            Ok::<_, Infallible>(Response {
                status,
                location: None,
                body: Vec::new(),
            })
        });
        let error = Client::with_transport(&mut transport)
            .detail("KIT", "B", None)
            .unwrap_err();
        assert!(matches!(
            (status, error),
            (401, Error::Unauthorized)
                | (403, Error::Forbidden)
                | (404, Error::NotFound)
                | (503, Error::Unavailable)
                | (201, Error::UnexpectedStatus(201))
        ));
    }

    let mut calls = 0;
    let mut client = Client::new(scope, |_, _| {
        calls += 1;
        Err::<Response, _>("fixture transport diagnostic")
    });
    let error = client.release("KIT", "B", version(1)).unwrap_err();
    assert!(matches!(error, Error::Transport(_)));
    assert_eq!(format!("{error:?}"), "Manufacturing transport failed");
    assert_eq!(calls, 1);
}

#[test]
fn async_bom_reads_use_the_same_pinned_exchanges() {
    let query = DirectoryQuery {
        q: Some("MACHINE".into()),
        revision: Some("A".into()),
        status: Some(StatusFilter::Released),
        as_of: Some("2026-12-12".into()),
        sort: Some(DirectorySort::Name),
        order: Some(SortOrder::Asc),
        limit: Some(1),
        ..DirectoryQuery::default()
    };
    let page = complete(async_exchange("directory").directory(&query, None)).unwrap();
    assert_eq!(page.items[0].summary.effective, Some(true));
    let next =
        complete(async_exchange("directory_next").directory(&query, page.next_after.as_ref()))
            .unwrap();
    assert_eq!(next.items[0].summary.identifier, "MACHINE-B/A");
    assert!(next.next_after.is_none());

    let detail = complete(async_exchange("detail").detail(
        "MACHINE-A",
        "A",
        Some(DetailInclude::ArticleStatus),
    ))
    .unwrap();
    assert_eq!(detail.summary.identifier, "MACHINE-A/A");
    assert_eq!(detail.lines[0].revision.as_deref(), Some("A"));
    assert_eq!(detail.revisions.unwrap()[1].identifier, "MACHINE-A/B");

    let mut explosion = ExplosionQuery {
        sku: "MACHINE-A".into(),
        revision: Some("A".into()),
        quantity: Some(WholeEa::new(10.try_into().unwrap())),
        view: Some(ExplosionView::Full),
        as_of: None,
    };
    let result = complete(async_exchange("explode").explode(&explosion)).unwrap();
    let screws = &result.materials.unwrap()[1];
    assert_eq!(screws.unit.as_str(), "EA");
    assert_eq!(screws.quantity.units(), 10 * (2 * 8 + 4 + 16));
    assert_eq!(
        result.tree.unwrap()[0].children[1].quantity.units(),
        10 * 2 * 8
    );
    explosion.revision = None;
    explosion.quantity = None;
    explosion.view = None;
    assert!(matches!(
        complete(async_exchange("ambiguous").explode(&explosion)),
        Err(Error::Conflict(Some(Problem {
            code: ProblemCode::AmbiguousRevision,
            ..
        })))
    ));

    let dated = complete(
        async_exchange("explode_effectivity").explode(&ExplosionQuery {
            sku: "KIT".into(),
            revision: Some("B".into()),
            quantity: None,
            view: Some(ExplosionView::Tree),
            as_of: Some("2026-12-12".into()),
        }),
    )
    .unwrap();
    assert!(dated.materials.is_none() && dated.assemblies.is_none());
    let tree = dated.tree.unwrap();
    assert_eq!(tree[0].revision.as_deref(), Some("Rev.01"));
    assert_eq!(tree[0].effective, Some(false));
    assert_eq!(tree[0].children[0].quantity.units(), 8);

    let mut usage = WhereUsedQuery {
        mode: Some(WhereUsedMode::Paths),
        limit: Some(1),
        ..WhereUsedQuery::default()
    };
    let page = complete(async_exchange("paths").where_used("SCREW-M8", &usage)).unwrap();
    assert!(page.complete);
    usage.after = page.next_after;
    let next = complete(async_exchange("paths_next").where_used("SCREW-M8", &usage)).unwrap();
    assert_eq!(next.items[0].cursor(), "MACHINE-A/A>FRAME/A");
}

#[test]
fn async_scope_and_request_bounds_fail_before_exchange() {
    let scope = scope(&fixture());
    let no_send = |_, _, _| -> Ready<Result<ResponseWithMetadata, Infallible>> {
        panic!("invalid input reached the transport")
    };
    for denied in [
        Scope {
            tenant_id: Default::default(),
            ..scope
        },
        Scope {
            organization_id: Default::default(),
            ..scope
        },
    ] {
        let client = AsyncClient::with_transport(AsyncScopedTransport::new(denied, no_send));
        assert!(matches!(
            complete(client.detail("KIT", "Rev.01", None)),
            Err(Error::InvalidInput(InputError::Scope))
        ));
    }

    let client = AsyncClient::with_transport(AsyncScopedTransport::new(scope, no_send));
    for revision in ["..", "Rev%2F1", "A/B", &"R".repeat(33)] {
        assert!(matches!(
            complete(client.detail("KIT", revision, None)),
            Err(Error::InvalidInput(InputError::Revision))
        ));
    }
    let query = DirectoryQuery {
        limit: Some(101),
        ..DirectoryQuery::default()
    };
    assert!(matches!(
        complete(client.directory(&query, None)),
        Err(Error::InvalidInput(InputError::PageLimit))
    ));
    let cursor = DirectoryCursor {
        key: "x".repeat(4097),
        sku: "KIT".into(),
        revision: "A".into(),
    };
    assert!(matches!(
        complete(client.directory(&DirectoryQuery::default(), Some(&cursor))),
        Err(Error::InvalidInput(InputError::Cursor))
    ));
    let max_label = format!("{}/{}", "K".repeat(32), "R".repeat(32));
    let query = WhereUsedQuery {
        after: Some(vec![max_label; 17].join(">")),
        ..WhereUsedQuery::default()
    };
    assert!(matches!(
        complete(client.where_used("CLIP", &query)),
        Err(Error::InvalidInput(InputError::Cursor))
    ));
}

#[test]
fn async_empty_pages_and_denials_are_distinct() {
    let query = DirectoryQuery {
        sku: Some("NO-SUCH-ASSEMBLY".into()),
        ..DirectoryQuery::default()
    };
    let directory = complete(async_exchange("directory_empty").directory(&query, None)).unwrap();
    assert!(directory.items.is_empty() && directory.next_after.is_none());
    let usage = complete(
        async_exchange("where_used_empty").where_used("NOT-USED", &WhereUsedQuery::default()),
    )
    .unwrap();
    assert!(usage.complete && usage.items.is_empty() && usage.next_after.is_none());

    let scope = scope(&fixture());
    for status in [401, 403, 404, 503] {
        let transport = AsyncScopedTransport::new(scope, |actual, _, _| {
            assert_eq!(actual, scope);
            ready(Ok::<_, Infallible>(ResponseWithMetadata {
                response: Response {
                    status,
                    location: None,
                    body: Vec::new(),
                },
                metadata: ResponseMetadata::default(),
            }))
        });
        let error =
            complete(AsyncClient::with_transport(transport).detail("KIT", "B", None)).unwrap_err();
        assert!(matches!(
            (status, error),
            (401, Error::Unauthorized)
                | (403, Error::Forbidden)
                | (404, Error::NotFound)
                | (503, Error::Unavailable)
        ));
    }
}

#[test]
fn async_rejects_missing_or_inconsistent_owner_evidence() {
    let fixture = fixture();
    let scope = scope(&fixture);
    let detail = &fixture["exchanges"]["detail"];
    let response = |case: &Value| {
        AsyncClient::with_transport(AsyncScopedTransport::new(scope, {
            let case = case.clone();
            move |_, _, _| ready(Ok::<_, Infallible>(with_json(fixture_response(&case))))
        }))
    };
    let mut malformed = detail.clone();
    malformed["response"]
        .as_object_mut()
        .unwrap()
        .remove("revisions");
    assert!(matches!(
        complete(response(&malformed).detail("MACHINE-A", "A", None)),
        Err(Error::InvalidResponse)
    ));
    malformed = detail.clone();
    malformed["response"]["identifier"] = json!("MACHINE-A/B");
    assert!(matches!(
        complete(response(&malformed).detail("MACHINE-A", "A", None)),
        Err(Error::InvalidResponse)
    ));
    let mut path = fixture["exchanges"]["paths"].clone();
    path["response"]["items"][0]["quantity_per_top_level_piece"] = json!("15");
    assert!(matches!(
        complete(response(&path).where_used("SCREW-M8", &WhereUsedQuery::default())),
        Err(Error::InvalidResponse)
    ));

    let query = ExplosionQuery {
        sku: "MACHINE-A".into(),
        revision: Some("A".into()),
        quantity: Some(WholeEa::new(10.try_into().unwrap())),
        view: Some(ExplosionView::Summary),
        as_of: None,
    };
    let mut projected = fixture["exchanges"]["explode"].clone();
    projected["response"]
        .as_object_mut()
        .unwrap()
        .remove("tree");
    let summary = complete(response(&projected).explode(&query)).unwrap();
    assert!(summary.tree.is_none());
    projected["response"]["tree"] = json!([]);
    assert!(matches!(
        complete(response(&projected).explode(&query)),
        Err(Error::InvalidResponse)
    ));
    projected["response"]["tree"] = Value::Null;
    assert!(matches!(
        complete(response(&projected).explode(&query)),
        Err(Error::InvalidResponse)
    ));

    let transport = AsyncScopedTransport::new(scope, |_, _, _| {
        ready(Ok::<_, Infallible>(ResponseWithMetadata {
            response: fixture_response(detail),
            metadata: ResponseMetadata::default(),
        }))
    });
    assert!(matches!(
        complete(AsyncClient::with_transport(transport).detail("MACHINE-A", "A", None)),
        Err(Error::InvalidResponse)
    ));
}

#[test]
fn a_measured_component_keeps_its_exact_quantity_and_unit() {
    let mut fixture = fixture();
    let item = &mut fixture["exchanges"]["paths"]["response"]["items"][0];
    let cable = json!({"value": "2.35", "unit": "M"});
    let step = item["steps"][1].as_object_mut().unwrap();
    step.remove("pieces");
    step.insert("quantity".into(), cable.clone());
    item["quantity_per_top_level_piece"] = json!("4.7");
    item["unit"] = json!("M");
    let items = &fixture["exchanges"]["paths"]["response"]["items"];
    let WhereUsedItem::Path { steps, unit, .. } = serde_json::from_value(items[0].clone()).unwrap()
    else {
        panic!("expected a path item");
    };
    assert_eq!((steps[1].pieces, unit.as_str()), (None, "M"));
    let pin = ComponentPin {
        requirement: None,
        sku: "CABLE".into(),
        revision: None,
        pieces: None,
        quantity: Some(serde_json::from_value(cable.clone()).unwrap()),
    };
    assert_eq!(
        serde_json::to_value(pin).unwrap(),
        json!({"sku": "CABLE", "quantity": cable})
    );
}
