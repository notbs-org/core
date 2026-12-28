use axum::http::HeaderValue;
use nabs_manufacturing::{
    ArticleStatus, AsyncClient, BomStatus, DetailInclude, DirectoryQuery, Error, ExplosionQuery,
    Scope, Unit, WhereUsedItem, WhereUsedQuery, WholeEa,
};
use nabs_owner_http::{AsyncScopedTransport, hyper_transport::Peer};
use serde::Deserialize;
use std::{collections::BTreeMap, env, fs::File, num::NonZeroU64, time::Duration};
use uuid::Uuid;

#[derive(Deserialize)]
struct Fixture {
    port: u16,
    tenant: Uuid,
    company_a: Uuid,
    company_b: Uuid,
    foreign_tenant: Uuid,
    foreign_company: Uuid,
    reader: String,
    author: String,
    no_plan_grant: String,
}

#[tokio::test]
#[ignore = "requires the live owner and signed synthetic actors from bom_structure.py"]
async fn scoped_sdk_reads() {
    let file = File::open(env::var_os("MANUFACTURING_BOM_SDK_FIXTURE").unwrap()).unwrap();
    let fixture: Fixture = serde_json::from_reader(file).unwrap();
    let peer = Peer::new(
        &format!("127.0.0.1:{}", fixture.port),
        "manufacturing",
        Duration::from_secs(3),
    )
    .unwrap();
    let client = |tenant_id, organization_id, token: &str| {
        let mut bearer = HeaderValue::from_str(&format!("Bearer {token}")).unwrap();
        bearer.set_sensitive(true);
        let peer = &peer;
        AsyncClient::with_transport(AsyncScopedTransport::new(
            Scope {
                tenant_id,
                organization_id,
            },
            move |scope, request, cap| {
                let bearer = bearer.clone();
                async move {
                    peer.send(&bearer, scope, request, cap, &[200, 400, 409, 422])
                        .await
                }
            },
        ))
    };
    let reader = client(fixture.tenant, fixture.company_a, &fixture.reader);
    let author = client(fixture.tenant, fixture.company_a, &fixture.author);
    let directory = DirectoryQuery {
        sku: Some("MACHINE-B".into()),
        limit: Some(1),
        ..Default::default()
    };
    let first = reader.directory(&directory, None).await.unwrap();
    assert_eq!(first.items[0].summary.identifier, "MACHINE-B/v1.0");
    let second = reader
        .directory(&directory, Some(first.next_after.as_ref().unwrap()))
        .await
        .unwrap();
    assert_eq!(second.items[0].summary.identifier, "MACHINE-B/v2.0");
    assert!(second.next_after.is_none());

    let detail = author
        .detail("MACHINE-B", "v2.0", Some(DetailInclude::ArticleStatus))
        .await
        .unwrap();
    assert_eq!(detail.summary.status, BomStatus::Released);
    assert_eq!(detail.summary.valid_from.as_deref(), Some("2027-01-01"));
    let history = detail.revisions.as_ref().unwrap();
    assert_eq!(
        history
            .iter()
            .map(|r| r.revision.as_str())
            .collect::<Vec<_>>(),
        ["v1.0", "v2.0"]
    );
    assert_eq!(detail.article_status, Some(ArticleStatus::Included));
    assert!(detail.lines.iter().all(|line| line.article.is_some()));

    let explosion = ExplosionQuery {
        sku: "MACHINE-A".into(),
        revision: Some("v1.0".into()),
        quantity: Some(WholeEa::new(NonZeroU64::new(10).unwrap())),
        view: None,
        as_of: None,
    };
    let result = reader.explode(&explosion).await.unwrap();
    assert_eq!(result.root.assembly.identifier, "MACHINE-A/v1.0");
    assert_eq!(result.quantity.get(), 10);
    assert_eq!(result.unit, Unit::Each);
    let materials = result.materials.unwrap();
    let totals: BTreeMap<_, _> = materials
        .iter()
        .map(|row| (row.sku.as_str(), row.quantity.units()))
        .collect();
    assert_eq!(totals, BTreeMap::from([("MOTOR", 20), ("SCREW-M8", 360)]));
    let newest = ExplosionQuery {
        sku: "MACHINE-B".into(),
        revision: None,
        as_of: Some("2027-06-01".into()),
        ..explosion.clone()
    };
    let newest = reader.explode(&newest).await.unwrap();
    assert_eq!(newest.root.assembly.identifier, "MACHINE-B/v2.0");

    let mut usage = WhereUsedQuery {
        revision: Some("v1.0".into()),
        as_of: Some("2026-06-01".into()),
        limit: Some(1),
        ..Default::default()
    };
    for (assembly, pieces) in [("MACHINE-A/v1.0", 2), ("MACHINE-B/v1.0", 1)] {
        let page = reader.where_used("DRIVE", &usage).await.unwrap();
        assert!(page.complete && page.incomplete_reason.is_none());
        let [
            WhereUsedItem::Path {
                top_level,
                quantity_per_top_level_piece,
                ..
            },
        ] = page.items.as_slice()
        else {
            panic!("expected one typed where-used path");
        };
        assert_eq!(top_level.identifier, assembly);
        assert_eq!(quantity_per_top_level_piece.units(), pieces);
        usage.after = page.next_after;
        assert_eq!(usage.after.as_deref(), (pieces == 2).then_some(assembly));
    }

    let other_company = client(fixture.tenant, fixture.company_b, &fixture.reader);
    assert!(matches!(
        other_company.explode(&explosion).await,
        Err(Error::NotFound)
    ));
    let empty = other_company.where_used("DRIVE", &usage).await.unwrap();
    assert!(empty.complete && empty.items.is_empty() && empty.next_after.is_none());
    for (tenant, company, token) in [
        (fixture.foreign_tenant, fixture.company_a, &fixture.reader),
        (fixture.tenant, fixture.foreign_company, &fixture.reader),
        (fixture.tenant, fixture.company_a, &fixture.no_plan_grant),
    ] {
        assert!(matches!(
            client(tenant, company, token)
                .detail("MACHINE-A", "v1.0", None)
                .await,
            Err(Error::Forbidden)
        ));
    }
    assert!(matches!(
        reader
            .detail("MACHINE-A", "v1.0", Some(DetailInclude::ArticleStatus))
            .await,
        Err(Error::Forbidden)
    ));
}
