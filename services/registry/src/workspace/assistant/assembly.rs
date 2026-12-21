//! Assembly to order: "Create assembly for order 42" prepares an assembly order for the order's
//! line whose article has a released bill of materials; "Complete assembly 7" prepares reporting
//! what its reserved components allow as finished. Preparing only reads; Manufacturing and
//! Inventory decide again when a person confirms.
use super::{
    actions::{Kind, Prepared, sales_order},
    process::{Run, part, text},
    tools::{Outcome, Tool},
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

/// Bills of materials looked up for one order; more lines are named, not checked.
const MAX_CHECKED_LINES: usize = 10;

fn count(value: &Value) -> Option<u64> {
    (value["unit"] == "EA")
        .then(|| text(&value["value"])?.parse().ok())
        .flatten()
}

fn canonical(value: &Value) -> Option<Uuid> {
    let text = value.as_str()?;
    Uuid::try_parse(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
}

/// Pieces still to build per order line: open assembly orders already cover them.
pub(super) fn in_assembly(orders: &Value, line: &str) -> u64 {
    orders["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|order| order["line_id"] == line)
        .filter_map(|order| count(&order["open"]))
        .sum()
}

pub(super) async fn prepare_order(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    let Some(order) = sales_order(run, number).await? else {
        return Ok(());
    };
    let (outcome, shipments) = run
        .read(Tool::OrderShipments, json!({"order_id": order}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::SHIPMENTS);
            return Ok(());
        }
        _ => {
            run.say(
                format!("Inventory has no open lines of order {number}."),
                format!("Das Lager hat keine offenen Positionen von Auftrag {number}."),
            );
            return Ok(());
        }
    }
    let (outcome, assemblies) = run
        .read(Tool::AssemblyOrders, json!({"sales_order_id": order}))
        .await?;
    if outcome == Outcome::Forbidden {
        run.refused(super::process::ASSEMBLY);
        return Ok(());
    }
    let mut candidates = Vec::new();
    let mut covered = Vec::new();
    for line in shipments["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .take(MAX_CHECKED_LINES)
    {
        let (Some(line_id), Some(sku)) = (canonical(&line["line_id"]), text(&line["sku"])) else {
            continue;
        };
        let outstanding = count(&line["outstanding"]).unwrap_or_default();
        let building = in_assembly(&assemblies, &line_id.to_string());
        if outstanding == 0 {
            continue;
        }
        let (outcome, _) = run.read(Tool::ReleasedBoms, json!({"sku": sku})).await?;
        match outcome {
            Outcome::Found if outstanding > building => {
                candidates.push((line_id, outstanding - building, part(line)));
            }
            Outcome::Found => covered.push(part(line)),
            Outcome::Forbidden => {
                run.refused(super::process::ASSEMBLY);
                return Ok(());
            }
            _ => {}
        }
    }
    let Some((line_id, quantity, article)) = candidates.first().cloned() else {
        if covered.is_empty() {
            run.say(
                format!("No open line of order {number} has a released bill of materials; its articles are bought, not assembled."),
                format!("Keine offene Position von Auftrag {number} hat eine freigegebene Stückliste; ihre Artikel werden gekauft, nicht montiert."),
            );
        } else {
            let covered = covered.join(", ");
            run.say(
                format!("Order {number} is already in assembly: {covered}."),
                format!("Auftrag {number} ist bereits in Montage: {covered}."),
            );
        }
        return Ok(());
    };
    let mut said = (
        format!(
            "Assemble {quantity} × {article} for order {number}. Inventory reserves the components; what is missing shows in the order's purchase proposal."
        ),
        format!(
            "{quantity} × {article} für Auftrag {number} montieren. Das Lager reserviert die Komponenten; was fehlt, steht im Bestellvorschlag des Auftrags."
        ),
    );
    if candidates.len() > 1 {
        let rest: Vec<_> = candidates[1..]
            .iter()
            .map(|(_, _, article)| article.as_str())
            .collect();
        let rest = rest.join(", ");
        said.0
            .push_str(&format!(" Ask again afterwards for: {rest}."));
        said.1
            .push_str(&format!(" Danach erneut fragen für: {rest}."));
    }
    run.say(said.0, said.1);
    let quantity = json!({"value": quantity.to_string(), "unit": "EA"});
    run.prepared = Some(Prepared {
        kind: Kind::AssemblyOrder,
        path: "/v1/manufacturing/assembly-orders".to_owned(),
        body: json!({
            "id": Uuid::new_v4(),
            "sales_order_id": order,
            "line_id": line_id,
            "quantity": quantity,
        }),
        summary: String::new(),
        details: json!({
            "sales_order": {"id": order, "order_number": number},
            "line": {"line_id": line_id, "article": article, "quantity": quantity},
        }),
    });
    Ok(())
}

/// Whole pieces the reserved components allow, at most what is open.
fn buildable(stock: &Value, open: u64) -> u64 {
    stock["components"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|component| {
            let per_unit = count(&component["per_unit"]).filter(|n| *n > 0);
            let reserved = count(&component["reserved"]).unwrap_or_default();
            per_unit.map_or(0, |per_unit| reserved / per_unit)
        })
        .fold(open, u64::min)
}

pub(super) async fn prepare_completion(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    let (outcome, mut found) = run
        .read(Tool::AssemblyOrders, json!({"number": number}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::ASSEMBLY);
            return Ok(());
        }
        _ => {
            run.say(
                format!("There is no assembly order {number} that you may see."),
                format!("Es gibt keinen Montageauftrag {number}, den Sie sehen dürfen."),
            );
            return Ok(());
        }
    }
    let assembly = found["items"][0].take();
    let id = canonical(&assembly["id"]).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let open = count(&assembly["open"]).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let article =
        part(&json!({"sku": assembly["sku"], "product_revision": assembly["bom_revision"]}));
    // Manufacturing names the Sales order; no extra read.
    let order = text(&assembly["sales_order_number"])
        .unwrap_or("?")
        .to_owned();
    if assembly["state"] == "cancelled" {
        run.say(
            format!("Assembly order {number} was cancelled with order {order}; its components were released."),
            format!("Montageauftrag {number} wurde mit Auftrag {order} storniert; seine Komponenten sind freigegeben."),
        );
        return Ok(());
    }
    if open == 0 {
        run.say(
            format!("Assembly order {number} is already finished."),
            format!("Montageauftrag {number} ist bereits fertig."),
        );
        return Ok(());
    }
    let (outcome, stock) = run
        .read(Tool::AssemblyStock, json!({"assembly_order_id": id}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::STOCK);
            return Ok(());
        }
        _ => return Err(StatusCode::SERVICE_UNAVAILABLE),
    }
    let missing: Vec<String> = stock["components"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|component| {
            let outstanding = count(&component["outstanding"]).filter(|n| *n > 0)?;
            Some(format!("{outstanding} {}", part(component)))
        })
        .collect();
    let missing = missing.join(", ");
    let quantity = buildable(&stock, open);
    if quantity == 0 {
        run.say(
            format!("Assembly order {number} cannot be finished yet; components still missing: {missing}."),
            format!("Montageauftrag {number} kann noch nicht fertiggemeldet werden; es fehlen noch Komponenten: {missing}."),
        );
        return Ok(());
    }
    let mut said = (
        format!(
            "Report {quantity} of {open} × {article} of assembly order {number} as finished: Inventory books the components out and the finished pieces in, reserved for order {order}."
        ),
        format!(
            "{quantity} von {open} × {article} aus Montageauftrag {number} fertigmelden: Das Lager bucht die Komponenten ab und die fertigen Stücke zu, reserviert für Auftrag {order}."
        ),
    );
    if quantity < open {
        said.0
            .push_str(&format!(" The rest waits for components: {missing}."));
        said.1
            .push_str(&format!(" Der Rest wartet auf Komponenten: {missing}."));
    }
    run.say(said.0, said.1);
    let quantity = json!({"value": quantity.to_string(), "unit": "EA"});
    run.prepared = Some(Prepared {
        kind: Kind::AssemblyCompletion,
        path: format!("/v1/manufacturing/assembly-orders/{id}/completions"),
        body: json!({"command_id": Uuid::new_v4(), "quantity": quantity}),
        summary: String::new(),
        details: json!({
            "assembly_order": {"id": id, "assembly_order_number": number,
                               "sales_order_number": assembly["sales_order_number"]},
            "article": article,
            "quantity": quantity,
            "components": stock["components"],
        }),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_components_bound_what_can_be_finished() {
        let pieces = |n: u64| json!({"value": n.to_string(), "unit": "EA"});
        let stock = json!({"components": [
            {"per_unit": pieces(2), "reserved": pieces(5)},
            {"per_unit": pieces(1), "reserved": pieces(4)},
        ]});
        assert_eq!(buildable(&stock, 3), 2);
        assert_eq!(buildable(&stock, 1), 1);
        let short = json!({"components": [{"per_unit": pieces(3), "reserved": pieces(2)}]});
        assert_eq!(buildable(&short, 3), 0);
        let orders = json!({"items": [
            {"line_id": "a", "open": pieces(2)},
            {"line_id": "a", "open": pieces(0)},
            {"line_id": "b", "open": pieces(1)},
        ]});
        assert_eq!(in_assembly(&orders, "a"), 2);
        assert_eq!(in_assembly(&json!(null), "a"), 0);
    }
}
