use super::{Reject, stock, store};
use crate::{item::Item, stock_admission};
use futures_util::FutureExt;
use mongodb::{
    ClientSession, Collection, Database, IndexModel,
    bson::{DateTime, Document, doc},
    error::{Error, Result},
    options::{Hint, IndexOptions},
};
use nabs_identity::Scope;
use uuid::Uuid;

const REVERSAL_INDEX: &str = "stock_transfer_reversal_v1";

pub(super) fn reversal_index() -> IndexModel {
    IndexModel::builder()
        .keys(doc! {
            "_id.tenantId": 1, "_id.organizationId": 1, "_id.warehouseId": 1, "intent.reverses": 1,
        })
        .options(
            IndexOptions::builder()
                .name(REVERSAL_INDEX.to_owned())
                .unique(true)
                .partial_filter_expression(doc! {"_id.kind": store::REVERSAL})
                .build(),
        )
        .build()
}

pub(super) struct Transfer {
    pub source: Uuid,
    pub destination: Uuid,
    pub item: Item,
    pub quantity: i32,
    pub business_reference: String,
}

pub(super) enum Action {
    Transfer(Transfer),
    Reverse { original: Uuid, reason: String },
}

pub(super) struct Command {
    pub movement_id: Uuid,
    pub expected_revision: i32,
    pub action: Action,
}

pub(super) async fn post(
    db: &Database,
    scope: Scope,
    warehouse: Uuid,
    command: Command,
) -> Result<(stock::Posted, bool)> {
    let movement_id = command.movement_id;
    let created = stock_admission::transaction(
        db,
        (db, scope, warehouse, command),
        |session, (db, scope, warehouse, command)| {
            post_once(db, session, *scope, *warehouse, command, None).boxed()
        },
    )
    .await?;
    Ok((stock::Posted { movement_id }, created))
}

async fn original_intent(
    ledger: &Collection<Document>,
    session: &mut ClientSession,
    key: &Document,
    original: Uuid,
) -> Result<Document> {
    let row = ledger
        .find_one(doc! {"_id": store::movement_key(key, store::TRANSFER, original)})
        .session(session)
        .await?
        .ok_or_else(|| Error::custom(Reject::Missing))?;
    if row.get_i32("schemaVersion") != Ok(stock::SCHEMA) {
        return Err(Error::custom("Unsupported stock transfer"));
    }
    row.get_document("intent").cloned().map_err(Error::custom)
}

pub(super) async fn post_once(
    db: &Database,
    session: &mut ClientSession,
    scope: Scope,
    warehouse: Uuid,
    command: &Command,
    expected_stock: Option<[i32; 2]>,
) -> Result<bool> {
    let key = store::key(scope, warehouse);
    let layout = store::load_for_update(db, &key, session).await?;
    let ledger = store::ledger(db);
    let (kind, mut intent) = match &command.action {
        Action::Transfer(transfer) => {
            let stock = stock::stock_key(scope, warehouse, &transfer.item);
            (
                store::TRANSFER,
                doc! {
                    "source": stock.located_balance_id(transfer.source),
                    "destination": stock.located_balance_id(transfer.destination),
                    "quantity": transfer.quantity,
                    "businessReference": &transfer.business_reference,
                },
            )
        }
        Action::Reverse { original, reason } => (
            store::REVERSAL,
            doc! {
                "reverses": original.to_string(),
                "reason": reason,
            },
        ),
    };
    intent.extend(doc! {
        "warehouseRevision": command.expected_revision, "actor": scope.actor.to_string(),
    });
    let id = store::movement_key(&key, kind, command.movement_id);
    if let Some(row) = ledger
        .find_one(doc! {"_id": &id})
        .session(&mut *session)
        .await?
    {
        if row.get_i32("schemaVersion") == Ok(stock::SCHEMA)
            && row.get_document("intent").is_ok_and(|saved| {
                intent
                    .iter()
                    .all(|(field, value)| saved.get(field) == Some(value))
            })
        {
            return Ok(false);
        }
        return Err(Error::custom(Reject::Conflict));
    }
    store::reject_reused_movement_id(&ledger, session, &key, command.movement_id).await?;
    if let Action::Reverse { original, .. } = command.action {
        let mut selector = store::scoped_warehouse(&key);
        selector
            .extend(doc! {"_id.kind": store::REVERSAL, "intent.reverses": original.to_string()});
        if ledger
            .find_one(selector)
            .hint(Hint::Name(REVERSAL_INDEX.into()))
            .session(&mut *session)
            .await?
            .is_some()
        {
            return Err(Error::custom(Reject::Conflict));
        }
        let original = original_intent(&ledger, session, &key, original).await?;
        // A transfer between warehouses is corrected by a new transfer back.
        let warehouse_of = |side: &str| {
            original
                .get_document(side)
                .and_then(|endpoint| endpoint.get_str("warehouseId"))
                .map_err(Error::custom)
        };
        if warehouse_of("source")? != warehouse_of("destination")? {
            return Err(Error::custom(Reject::Conflict));
        }
        intent.extend(doc! {
            "source": original.get_document("destination").map_err(Error::custom)?,
            "destination": original.get_document("source").map_err(Error::custom)?,
            "quantity": original.get_i32("quantity").map_err(Error::custom)?,
            "businessReference": original.get_str("businessReference").map_err(Error::custom)?,
        });
    }
    let source = intent.get_document("source").map_err(Error::custom)?;
    let destination = intent.get_document("destination").map_err(Error::custom)?;
    if !layout.warehouse.active || layout.warehouse.revision != command.expected_revision {
        return Err(Error::custom(Reject::Conflict));
    }
    for endpoint in [source, destination] {
        let location = endpoint.get_str("locationId").map_err(Error::custom)?;
        let location = Uuid::parse_str(location).map_err(Error::custom)?;
        if !layout.location(location).map_err(Error::custom)?.active {
            return Err(Error::custom(Reject::Conflict));
        }
    }
    // Both endpoints are located stock. The layout fence serializes all
    // writes to these buckets, including putaway and deactivation.
    let quantity = intent.get_i32("quantity").map_err(Error::custom)?;
    if quantity <= 0 {
        return Err(Error::custom("Invalid transfer quantity"));
    }
    stock::move_free(db, session, [source, destination], quantity, expected_stock).await?;
    ledger.insert_one(doc! {
        "_id": id, "intent": intent, "schemaVersion": stock::SCHEMA, "createdAt": DateTime::now(),
    }).session(session).await?;
    Ok(true)
}
