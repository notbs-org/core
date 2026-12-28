//! Assembly to order: "Create assembly for order 42" prepares an assembly order for the order's
//! line whose article has a released bill of materials; "Complete assembly 7" prepares reporting
//! what its reserved components allow as finished. Preparing only reads; Manufacturing and
//! Inventory decide again when a person confirms.
use super::{
    Language,
    actions::{Kind, Prepared, assembly_number, sales_order},
    process::{Run, bare, order_missing, part, quantity, text},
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

/// Whole pieces or thousandths of a measure, the same for every quantity in one unit.
fn steps(value: &Value) -> Option<u64> {
    let steps = nabs_stock_steps::total(&quantity(value)?, "EA")?;
    u64::try_from(steps).ok()
}

/// Whole pieces the reserved components allow, at most what is open.
fn buildable(stock: &Value, open: u64) -> u64 {
    stock["components"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|component| {
            let (per_unit, reserved) = (&component["per_unit"], &component["reserved"]);
            if per_unit["unit"] != reserved["unit"] {
                return 0;
            }
            let per_unit = steps(per_unit).filter(|n| *n > 0);
            per_unit.map_or(0, |n| steps(reserved).unwrap_or_default() / n)
        })
        .fold(open, u64::min)
}

/// What is asked about one assembly order.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum About {
    Missing,
    /// How many can be finished now, or which Sales order it is for.
    State,
}

/// "Was fehlt für die Montage? (AO-00000001)", "Kann ich davon schon ein Stück fertigmelden?":
/// a question about one assembly order, never a request to complete it.
pub(super) fn question(lower: &str) -> Option<(About, String, Language)> {
    const ASKING: &[&str] = &[
        "was", "wie", "wieviel", "wieviele", "warum", "kann", "können", "fehlt", "fehlen", "ist",
        "sind", "welche", "welcher", "zu", "für", "what", "how", "why", "can", "is", "are",
        "which",
    ];
    const REQUEST: &[&str] = &["du", "bitte", "you", "please"];
    const MISSING: &[&str] = &[
        "fehlt",
        "fehlen",
        "blockiert",
        "missing",
        "blocks",
        "blocked",
    ];
    const GERMAN: &[&str] = &[
        "fertig",
        "fertigmelden",
        "fertiggemeldet",
        "fertigstellen",
        "baubar",
        "gebaut",
        "auftrag",
        "kundenauftrag",
    ];
    const ENGLISH: &[&str] = &[
        "finish",
        "finished",
        "complete",
        "completed",
        "built",
        "ready",
        "sales",
    ];
    let words: Vec<&str> = lower.split_whitespace().map(bare).collect();
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    let numbers: Vec<String> = words
        .iter()
        .filter_map(|word| assembly_number(word))
        .collect();
    let [number] = numbers.as_slice() else {
        return None;
    };
    if !ASKING.contains(words.first()?) || has(REQUEST) || lower.contains("so-") {
        return None;
    }
    let language = if has(GERMAN) || has(&["fehlt", "fehlen", "blockiert"]) {
        Language::German
    } else {
        Language::English
    };
    if has(MISSING) {
        Some((About::Missing, number.clone(), language))
    } else {
        (has(GERMAN) || has(ENGLISH)).then(|| (About::State, number.clone(), language))
    }
}

/// How far the assembly order is and what it can finish now; what is missing comes from its
/// Sales order, where buying and making the parts is followed.
pub(super) async fn answer(
    run: &mut Run<'_>,
    about: About,
    number: &str,
) -> Result<(), StatusCode> {
    let (outcome, mut found) = run
        .read(Tool::AssemblyOrders, json!({"number": number}))
        .await?;
    if outcome == Outcome::Forbidden {
        run.refused(super::process::ASSEMBLY);
        return Ok(());
    }
    if outcome != Outcome::Found {
        run.say(
            format!("There is no assembly order {number} that you may see."),
            format!("Es gibt keinen Montageauftrag {number}, den du sehen darfst."),
        );
        return Ok(());
    }
    let assembly = found["items"][0].take();
    let id = canonical(&assembly["id"]).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let pieces = |key: &str| count(&assembly[key]).ok_or(StatusCode::SERVICE_UNAVAILABLE);
    let (open, done, planned) = (pieces("open")?, pieces("completed")?, pieces("quantity")?);
    let article =
        part(&json!({"sku": assembly["sku"], "product_revision": assembly["bom_revision"]}));
    let order = text(&assembly["sales_order_number"]);
    let (of, von) = order.map_or_else(Default::default, |order| {
        (
            format!(" for order {order}"),
            format!(" für Auftrag {order}"),
        )
    });
    run.say(
        format!("Assembly order {number}{of}: {done} of {planned} × {article} finished."),
        format!("Montageauftrag {number}{von}: {done} von {planned} × {article} fertig."),
    );
    if assembly["state"] == "cancelled" {
        run.say("It was cancelled.".into(), "Er wurde storniert.".into());
        return Ok(());
    }
    if open == 0 {
        return Ok(());
    }
    let (outcome, stock) = run
        .read(Tool::AssemblyStock, json!({"assembly_order_id": id}))
        .await?;
    // Its Sales order says more than the components: what is ordered, late or to be made.
    let order = order.filter(|_| {
        about == About::Missing && run.granted.contains(&Tool::SalesOrderByNumber.catalog())
    });
    match outcome {
        Outcome::Found => {
            let now = buildable(&stock, open);
            run.say(
                format!(
                    "The reserved components are enough to finish {now} of the {open} open now."
                ),
                format!("Die reservierten Komponenten reichen jetzt für {now} von {open} offenen."),
            );
            let missing = outstanding(&stock);
            if order.is_none() && !missing.is_empty() {
                run.say(
                    format!("Still missing: {missing}."),
                    format!("Es fehlen noch: {missing}."),
                );
            }
        }
        Outcome::Forbidden => run.refused(super::process::STOCK),
        _ => return Err(StatusCode::SERVICE_UNAVAILABLE),
    }
    match order {
        Some(order) => order_missing(run, order, false).await,
        None => Ok(()),
    }
}

/// The components an assembly order still waits for, "4 BG-4002 A, 2.35 M PRT-3170".
fn outstanding(stock: &Value) -> String {
    stock["components"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|component| {
            let outstanding = quantity(&component["outstanding"])?;
            if !outstanding.value.is_positive() {
                return None;
            }
            Some(match outstanding.unit.as_str() {
                "EA" => format!("{} {}", outstanding.value, part(component)),
                _ => format!("{outstanding} {}", part(component)),
            })
        })
        .collect::<Vec<_>>()
        .join(", ")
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
                format!("Es gibt keinen Montageauftrag {number}, den du sehen darfst."),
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
    let missing = outstanding(&stock);
    let quantity = buildable(&stock, open);
    if quantity == 0 {
        run.say(
            format!("Components of assembly order {number} are still missing: {missing}. If the pieces are finished anyway, report that in the assembly order; the missing parts are fitted later."),
            format!("Bei Montageauftrag {number} fehlen noch Komponenten: {missing}. Ist trotzdem alles fertig, melde es im Montageauftrag fertig; fehlende Teile werden nachgereicht."),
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
    fn a_question_names_its_assembly_order() {
        let about = |text: &str| question(text).map(|(about, number, _)| (about, number));
        let number = || "AO-00000001".to_owned();
        assert_eq!(
            about("was fehlt für die montage? (ao-00000001)"),
            Some((About::Missing, number()))
        );
        assert_eq!(
            about("kann ich davon schon ein stück fertigmelden? (ao-00000001)"),
            Some((About::State, number()))
        );
        assert_eq!(
            about("welcher kundenauftrag gehört dazu? (ao-00000001)"),
            Some((About::State, number()))
        );
        assert_eq!(about("complete assembly ao-00000001"), None);
        assert_eq!(about("kannst du ao-00000001 bitte fertigmelden?"), None);
    }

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
        // 7 M of a cable are enough for two lamps of 2.35 M.
        let metres = |value: &str| json!({"value": value, "unit": "M"});
        let mut cable = json!({"sku": "PRT-1", "per_unit": metres("2.35"),
                               "reserved": metres("7"), "outstanding": metres("0.05")});
        assert_eq!(buildable(&json!({"components": [cable]}), 3), 2);
        assert_eq!(outstanding(&json!({"components": [cable]})), "0.05 M PRT-1");
        cable["reserved"] = metres("7.05");
        assert_eq!(buildable(&json!({"components": [cable]}), 3), 3);
        let orders = json!({"items": [
            {"line_id": "a", "open": pieces(2)},
            {"line_id": "a", "open": pieces(0)},
            {"line_id": "b", "open": pieces(1)},
        ]});
        assert_eq!(in_assembly(&orders, "a"), 2);
        assert_eq!(in_assembly(&json!(null), "a"), 0);
    }
}
