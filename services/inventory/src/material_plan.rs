use crate::values::count_unit;
use crate::{
    line_key,
    netting::{self, Item, NetError, NetRow, Node},
    owner_http,
    preview::{self, Warehouse},
    query::{Inventory, authorize},
    stock_admission,
};
use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
};
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Collection, Database,
    bson::{self, Bson, Document, doc},
    error::{Error, Result as MongoResult},
};
use nabs_identity::Scope;
use nabs_manufacturing::{
    GROSS_REQUIREMENTS_PATH, GrossRequirements, GrossRequirementsDemand, WholeEa,
};
use nabs_owner_http::{Method, Request, Scope as OwnerScope};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, num::NonZeroU64};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

mod exact;
pub(crate) use exact::saved::relay::run as relay_exact;
pub(super) mod handoff;
pub(super) mod shortage_notification;
pub(super) mod shortages;

const CONFLICT: StatusCode = StatusCode::CONFLICT;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
const READ: &str = "inventory.material-plan.read";
const CREATE: &str = "inventory.material-plan.create";

#[derive(Deserialize, Serialize)]
pub(super) struct Plan {
    #[serde(with = "uuid::serde::hyphenated")]
    id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    order_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    line_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    warehouse_id: Uuid,
    #[serde(with = "uuid::serde::hyphenated")]
    source_event_id: Uuid,
    pub(crate) sku: String,
    pub(crate) product_revision: String,
    pieces: String,
    unit: String,
    created_at: String,
    production: Vec<PlanRow>,
    materials: Vec<PlanRow>,
}

#[derive(Deserialize, Serialize)]
struct PlanRow {
    #[serde(flatten)]
    item: Item,
    requested: String,
    reserved: String,
    uncovered: String,
}

impl PlanRow {
    fn new(item: Item, row: NetRow) -> Self {
        Self {
            item,
            requested: row.requested.to_string(),
            reserved: row.reserved.to_string(),
            uncovered: row.uncovered().to_string(),
        }
    }

    fn checked(&self) -> Option<NetRow> {
        let pieces = |s: &str| {
            if s == "0" {
                Some(0)
            } else {
                netting::positive(s)
            }
        };
        let requested = netting::positive(&self.requested)?;
        let reserved = pieces(&self.reserved)?;
        let uncovered = pieces(&self.uncovered)?;
        (self.item.valid() && reserved + uncovered == requested).then_some(NetRow {
            requested,
            reserved,
        })
    }
}

#[derive(Deserialize)]
struct Record {
    plan: Plan,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlanPath {
    Legacy,
    Exact,
}

pub(crate) enum PathError {
    OtherMajor,
    Invalid,
}

impl From<PathError> for StatusCode {
    fn from(error: PathError) -> Self {
        match error {
            PathError::OtherMajor => Self::NOT_FOUND,
            PathError::Invalid => UNAVAILABLE,
        }
    }
}

fn plan_path(record: &Document) -> Result<PlanPath, PathError> {
    let path = match record.get("planningPath") {
        None => Ok(PlanPath::Legacy),
        Some(Bson::String(path)) if path == "legacy-v1" => Ok(PlanPath::Legacy),
        Some(Bson::String(path)) if path == "exact-v2" => Ok(PlanPath::Exact),
        _ => Err(PathError::Invalid),
    }?;
    match (path, record.get("schemaVersion")) {
        (PlanPath::Legacy, None | Some(Bson::Int32(1)))
        | (PlanPath::Exact, Some(Bson::Int32(2))) => Ok(path),
        _ => Err(PathError::Invalid),
    }
}

pub(crate) fn require_legacy(record: &Document) -> Result<(), PathError> {
    match plan_path(record)? {
        PlanPath::Legacy
            if !record.contains_key("exactPlan") && !record.contains_key("exactSavedPlan") =>
        {
            Ok(())
        }
        PlanPath::Legacy => Err(PathError::Invalid),
        PlanPath::Exact => Err(PathError::OtherMajor),
    }
}

fn legacy_record<T: serde::de::DeserializeOwned>(record: Document) -> Result<T, StatusCode> {
    require_legacy(&record)?;
    bson::from_document(record).map_err(|_| UNAVAILABLE)
}

fn admitted_path(record: &Document, requested: PlanPath) -> Result<(), StatusCode> {
    if plan_path(record)? != requested {
        return Err(CONFLICT);
    }
    Ok(())
}

struct Demand {
    order: Uuid,
    line: Uuid,
    warehouse: Warehouse,
    root: Item,
    pieces: i32,
    event: Uuid,
    source_stock: Document,
}

impl Demand {
    fn read(scope: Scope, order: Uuid, line: Uuid, row: &Document) -> Option<Self> {
        let stock = row.get_document("stock").ok()?;
        if stock.get_str("unit") != Ok(count_unit())
            || stock.get_str("tenantId").ok()? != scope.tenant.to_string()
            || stock.get_str("organizationId").ok()? != scope.organization.to_string()
        {
            return None;
        }
        let pieces = row.get_i32("outstanding").ok()?;
        if !(0..=1000).contains(&pieces) {
            return None;
        }
        Some(Self {
            order,
            line,
            pieces,
            warehouse: Warehouse {
                tenant: scope.tenant,
                organization: scope.organization,
                id: Uuid::parse_str(stock.get_str("warehouseId").ok()?).ok()?,
            },
            root: Item {
                sku: stock.get_str("catalogSku").ok()?.into(),
                revision: Some(stock.get_str("productRevision").ok()?.into()),
            },
            event: Uuid::parse_str(row.get_str("sourceEventId").ok()?).ok()?,
            source_stock: stock.clone(),
        })
    }
}

#[derive(Debug)]
enum PlanningFailure {
    LineChanged,
    Net(NetError),
}

fn key(scope: Scope, order: Uuid, line: Uuid) -> Result<Document, StatusCode> {
    if order.is_nil() || line.is_nil() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(line_key(
        &preview::scoped(scope.tenant, scope.organization),
        order,
        line,
    ))
}

fn plans(db: &Database) -> Collection<Document> {
    db.collection("material_plans")
}

fn plan_filter(id: &Document, automation: Option<Warehouse>) -> Document {
    let mut filter = doc! {"_id": id};
    if let Some(warehouse) = automation {
        filter.insert("plan.warehouse_id", warehouse.id.to_string());
    }
    filter
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum PlanView {
    Legacy(Plan),
    Exact(exact::Plan),
    ExactSaved(exact::saved::View),
}

pub(super) async fn get(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((order, line)): Path<(Uuid, Uuid)>,
) -> Result<Json<PlanView>, StatusCode> {
    read(&state, &headers, order, line, PlanPath::Legacy)
        .await
        .map(Json)
}

async fn read(
    state: &Inventory,
    headers: &HeaderMap,
    order: Uuid,
    line: Uuid,
    path: PlanPath,
) -> Result<PlanView, StatusCode> {
    let scope = authorize(&state.auth, headers, READ)?;
    let id = key(scope, order, line)?;
    let selector = plan_filter(&id, state.automation_warehouse_for(scope)?);
    let record = plans(&state.db)
        .find_one(selector)
        .await
        .map_err(|_| UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    project(record, order, line, path)
}

fn project(
    record: Document,
    order: Uuid,
    line: Uuid,
    path: PlanPath,
) -> Result<PlanView, StatusCode> {
    if plan_path(&record)? != path {
        return Err(StatusCode::NOT_FOUND);
    }
    match path {
        PlanPath::Legacy => Ok(PlanView::Legacy(legacy_record::<Record>(record)?.plan)),
        PlanPath::Exact if record.contains_key("exactSavedPlan") => {
            exact::saved::read(&record, order, line).map(PlanView::ExactSaved)
        }
        PlanPath::Exact => exact::read(record, order, line).map(PlanView::Exact),
    }
}

pub(super) async fn create(
    State(state): State<Inventory>,
    headers: HeaderMap,
    Path((order, line)): Path<(Uuid, Uuid)>,
    Extension(notification_scope): Extension<Option<Scope>>,
    body: Bytes,
) -> Result<(StatusCode, Json<Plan>), StatusCode> {
    let scope = authorize(&state.auth, &headers, CREATE)?;
    authorize(&state.auth, &headers, "manufacturing.plan.read")?;
    if !body.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let id = key(scope, order, line)?;
    let automation = state.automation_warehouse_for(scope)?;
    let selector = plan_filter(&id, automation);
    if let Some(record) = plans(&state.db)
        .find_one(selector)
        .await
        .map_err(|_| UNAVAILABLE)?
    {
        admitted_path(&record, PlanPath::Legacy)?;
        return Ok((StatusCode::OK, Json(legacy_record::<Record>(record)?.plan)));
    }
    let selector = state.reservation_filter(scope, &id)?;
    let row = preview::reservations(&state.db)
        .find_one(selector)
        .await
        .map_err(|_| UNAVAILABLE)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let demand = Demand::read(scope, order, line, &row).ok_or(UNAVAILABLE)?;
    if demand.warehouse == preview::AUTOMATION_WAREHOUSE && automation.is_none() {
        return Err(StatusCode::FORBIDDEN);
    }
    if demand.pieces == 0 || row.contains_key("cancellation") {
        return Err(CONFLICT);
    }
    let tree = fetch_pinned(&headers, scope, &demand).await?;
    let (plan, created) = persist(&state.db, scope, id, &demand, &tree, notification_scope)
        .await
        .map_err(planning_status)?;
    Ok((
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(plan),
    ))
}

fn planning_status(error: Error) -> StatusCode {
    if let Some(status) = error.get_custom::<StatusCode>() {
        return *status;
    }
    match error.get_custom::<PlanningFailure>() {
        Some(
            PlanningFailure::LineChanged
            | PlanningFailure::Net(NetError::InvalidStructure | NetError::QuantityLimit),
        ) => CONFLICT,
        _ => UNAVAILABLE,
    }
}

async fn fetch_pinned(
    headers: &HeaderMap,
    scope: Scope,
    demand: &Demand,
) -> Result<Vec<Node>, StatusCode> {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let revision = demand.root.revision.as_deref().ok_or(UNAVAILABLE)?;
    let pieces = NonZeroU64::try_from(u64::try_from(demand.pieces).map_err(|_| UNAVAILABLE)?)
        .map_err(|_| UNAVAILABLE)?;
    let preview = GrossRequirementsDemand::new(&demand.root.sku, revision, WholeEa::new(pieces))
        .map_err(|_| UNAVAILABLE)?;
    let request = Request::encode(Method::Post, GROSS_REQUIREMENTS_PATH.into(), Some(&preview))
        .map_err(|_| UNAVAILABLE)?;
    let scope = OwnerScope {
        tenant_id: scope.tenant,
        organization_id: scope.organization,
    };
    let peer = owner_http::peer("manufacturing:8090", "manufacturing")?;
    let reply = peer
        .send(bearer, scope, request, 256 * 1024, &[200])
        .await
        .map_err(|_| UNAVAILABLE)?;
    match StatusCode::from_u16(reply.response.status).map_err(|_| UNAVAILABLE)? {
        StatusCode::OK => {
            let plan: GrossRequirements = reply.response.decode().map_err(|_| UNAVAILABLE)?;
            netting::checked(plan, &demand.root, demand.pieces).map_err(|_| CONFLICT)
        }
        StatusCode::NOT_FOUND | StatusCode::CONFLICT | StatusCode::UNPROCESSABLE_ENTITY => {
            Err(CONFLICT)
        }
        status @ (StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED) => Err(status),
        _ => Err(UNAVAILABLE),
    }
}

async fn persist(
    db: &Database,
    scope: Scope,
    id: Document,
    demand: &Demand,
    tree: &[Node],
    notification_scope: Option<Scope>,
) -> mongodb::error::Result<(Plan, bool)> {
    let plan_id = Uuid::new_v4();
    let created_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(Error::custom)?;
    let stock_keys: BTreeMap<_, _> = netting::items(tree)
        .into_iter()
        .map(|item| {
            let key = demand
                .warehouse
                .stock_key(&item.sku, item.revision.as_deref());
            (item, key)
        })
        .collect();
    let selectors = stock_keys.values().cloned().collect::<Vec<_>>();
    let ctx = PlanTransaction {
        plans: plans(db),
        reservations: preview::reservations(db),
        balances: db.collection("balances"),
        db,
        id,
        demand,
        tree,
        stock_keys,
        selectors,
        plan_id,
        created_at,
        actor: scope.actor,
        notification_scope,
    };
    stock_admission::transaction(db, ctx, |session, ctx| commit_plan(session, ctx).boxed()).await
}

struct PlanTransaction<'a> {
    plans: Collection<Document>,
    reservations: Collection<Document>,
    balances: Collection<Document>,
    db: &'a Database,
    id: Document,
    demand: &'a Demand,
    tree: &'a [Node],
    stock_keys: BTreeMap<Item, Document>,
    selectors: Vec<Document>,
    plan_id: Uuid,
    created_at: String,
    actor: Uuid,
    notification_scope: Option<Scope>,
}

async fn claim_reservation(
    session: &mut ClientSession,
    reservations: &Collection<Document>,
    id: &Document,
    demand: &Demand,
    plan_id: Uuid,
) -> MongoResult<()> {
    // Both planning paths serialize on the same open reservation and insert
    // under the same material_plans _id in this transaction.
    let claimed = reservations
        .update_one(
            doc! {
                "_id": id, "sourceEventId": demand.event.to_string(), "stock": &demand.source_stock,
                "outstanding": demand.pieces, "materialPlanId": {"$exists": false},
                "cancellation": {"$exists": false}
            },
            doc! {"$set": {"materialPlanId": plan_id.to_string()}},
        )
        .session(&mut *session)
        .await?;
    if claimed.matched_count != 1 {
        return Err(Error::custom(PlanningFailure::LineChanged));
    }
    Ok(())
}

async fn commit_plan(
    session: &mut ClientSession,
    ctx: &PlanTransaction<'_>,
) -> mongodb::error::Result<(Plan, bool)> {
    let PlanTransaction {
        plans,
        reservations,
        balances,
        db,
        id,
        demand,
        tree,
        stock_keys,
        selectors,
        plan_id,
        created_at,
        actor,
        notification_scope,
    } = ctx;
    if let Some(existing) = plans
        .find_one(doc! {"_id": id})
        .session(&mut *session)
        .await?
    {
        admitted_path(&existing, PlanPath::Legacy).map_err(Error::custom)?;
        let record: Record = legacy_record(existing).map_err(Error::custom)?;
        if demand.warehouse == preview::AUTOMATION_WAREHOUSE
            && record.plan.warehouse_id != demand.warehouse.id
        {
            return Err(Error::custom(PlanningFailure::LineChanged));
        }
        return Ok((record.plan, false));
    }
    claim_reservation(session, reservations, id, demand, *plan_id).await?;
    stock_admission::legacy(db, &demand.source_stock, session).await?;
    for stock in selectors {
        stock_admission::legacy(db, stock, session).await?;
    }
    let mut available = BTreeMap::new();
    let mut cursor = balances
        .find(doc! {"_id": {"$in": selectors}})
        .session(&mut *session)
        .await?;
    while let Some(row) = cursor.next(&mut *session).await {
        let row = row?;
        let key = row.get_document("_id").map_err(Error::custom)?;
        let revision = match key.get("productRevision") {
            Some(Bson::Null) => None,
            Some(Bson::String(value)) => Some(value.clone()),
            _ => return Err(Error::custom(PlanningFailure::LineChanged)),
        };
        let item = Item {
            sku: key.get_str("catalogSku").map_err(Error::custom)?.into(),
            revision,
        };
        available.insert(
            item,
            crate::legacy_stock::available(&row).map_err(Error::custom)?,
        );
    }
    let rows = netting::allocate(tree, demand.pieces, available)
        .map_err(|error| Error::custom(PlanningFailure::Net(error)))?;
    let mut production = vec![PlanRow::new(
        demand.root.clone(),
        NetRow {
            requested: demand.pieces,
            reserved: 0,
        },
    )];
    let mut materials = Vec::new();
    for (item, allocation) in rows {
        if allocation.reserved > 0 {
            let stock = stock_keys
                .get(&item)
                .ok_or_else(|| Error::custom(PlanningFailure::LineChanged))?;
            let updated = balances
                .update_one(
                    doc! {"_id": stock, "available": {"$gte": allocation.reserved}},
                    doc! {"$inc": {"available": -allocation.reserved}},
                )
                .session(&mut *session)
                .await?;
            if updated.matched_count != 1 {
                return Err(Error::custom(PlanningFailure::LineChanged));
            }
        }
        let is_assembly = item.revision.is_some();
        let row = PlanRow::new(item, allocation);
        if is_assembly {
            production.push(row);
        } else {
            materials.push(row);
        }
    }
    let plan = Plan {
        id: *plan_id,
        order_id: demand.order,
        line_id: demand.line,
        warehouse_id: demand.warehouse.id,
        source_event_id: demand.event,
        sku: demand.root.sku.clone(),
        product_revision: demand
            .root
            .revision
            .clone()
            .ok_or_else(|| Error::custom(PlanningFailure::LineChanged))?,
        pieces: demand.pieces.to_string(),
        unit: count_unit().into(),
        created_at: created_at.clone(),
        production,
        materials,
    };
    let mut record = doc! {
        "_id": id, "schemaVersion": 1, "planningPath": "legacy-v1", "createdBy": actor.to_string(),
        "structure": bson::to_bson(tree).map_err(Error::custom)?,
        "plan": bson::to_document(&plan).map_err(Error::custom)?,
    };
    if let Some(scope) = notification_scope
        && scope.tenant == demand.warehouse.tenant
        && scope.organization == demand.warehouse.organization
        && let Some(pending) = shortage_notification::prepare(db, session, *scope, &plan).await?
    {
        record.insert(
            "shortageNotification",
            bson::to_document(&pending).map_err(Error::custom)?,
        );
    }
    plans.insert_one(record).session(session).await?;
    Ok((plan, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_plan_reads_through_the_mongodb_wire_decoder() {
        let id = "ea0c1030-10d8-42f4-8bbc-f42687ef52ec";
        let view = serde_json::json!({
            "id": id, "order_id": id, "line_id": id, "warehouse_id": id, "source_event_id": id,
            "sku": "NM-1000", "product_revision": "A", "pieces": "10", "unit": "EA",
            "created_at": "2026-11-28T08:00:00Z",
            "production": [{"sku": "NM-1000", "revision": "A", "requested": "10", "reserved": "0", "uncovered": "10"}],
            "materials": [{"sku": "NM-ENDPLATE", "revision": null, "requested": "20", "reserved": "8", "uncovered": "12"}],
        });
        let plan: Plan = serde_json::from_value(view.clone()).unwrap();
        let record = doc! { "plan": bson::to_document(&plan).unwrap() };
        let wire = bson::to_vec(&record).unwrap();
        let decoded: Record = legacy_record(bson::from_slice(&wire).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(decoded.plan).unwrap(), view);

        let mut marked = record;
        marked.insert("planningPath", "legacy-v1");
        assert!(legacy_record::<Record>(marked.clone()).is_ok());
        // Even a numerically compatible plan cannot be read in the wrong major.
        marked.insert("planningPath", "exact-v2");
        marked.insert("schemaVersion", 2);
        assert_eq!(
            legacy_record::<Record>(marked.clone()).err(),
            Some(StatusCode::NOT_FOUND)
        );
        marked.insert("planningPath", Bson::Null);
        assert_eq!(legacy_record::<Record>(marked).err(), Some(UNAVAILABLE));
    }
}
