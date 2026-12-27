//! The draft of a bill of materials with all its lines. Releasing it stays with a person in
//! Manufacturing, who checks it there first.
use super::{
    Kind, Prepared,
    actions::{self, Item, Wanted},
    papers,
    process::{Run, text},
};
use crate::workspace::owner::Owner;
use axum::http::StatusCode;
use serde_json::{Value, json};

/// As many lines as one version has.
pub(super) const MAX_LINES: usize = 100;

pub(super) async fn prepare(
    run: &mut Run<'_>,
    of: String,
    wanted: Vec<Wanted>,
) -> Result<(), StatusCode> {
    let Some((sku, name)) = actions::article(run, Item::Text(of)).await? else {
        return Ok(());
    };
    let mut lines: Vec<(String, String, u32)> = Vec::new();
    let mut unknown = false;
    for (quantity, item) in wanted.into_iter().map(Wanted::parts) {
        // Every unknown one is named, so that they can be created in one go.
        let Some((part, part_name)) = actions::article(run, item).await? else {
            unknown = true;
            continue;
        };
        if part == sku {
            run.say(
                format!("{sku} cannot be a part of itself."),
                format!("{sku} kann nicht in sich selbst stecken."),
            );
            return Ok(());
        }
        if lines.iter().any(|(listed, ..)| *listed == part) {
            run.say(
                format!("{part} is listed twice; name it once with all its pieces."),
                format!("{part} steht doppelt darin; nenn ihn einmal mit allen Stück."),
            );
            return Ok(());
        }
        lines.push((part, part_name, quantity));
    }
    if unknown {
        return Ok(());
    }
    let skus: Vec<&str> = std::iter::once(sku.as_str())
        .chain(lines.iter().map(|(part, ..)| part.as_str()))
        .collect();
    let mut known = Vec::new();
    for skus in skus.chunks(MAX_LINES) {
        let path = format!("/v1/manufacturing/bom-articles?skus={}", skus.join(","));
        let page = papers::get(run, Owner::Manufacturing, path, "bom_articles").await?;
        known.extend(page["items"].as_array().cloned().unwrap_or_default());
    }
    let versions = |sku: &str| {
        known
            .iter()
            .find(|row| text(&row["sku"]) == Some(sku))
            .and_then(|row| row["revisions"].as_array())
            .cloned()
            .unwrap_or_default()
    };
    if versions(&sku).iter().any(|row| row["status"] == "draft") {
        run.say(
            format!("{sku} already has a draft bill of materials; read it with version draft and change it in Manufacturing."),
            format!("{sku} hat schon einen Stücklistenentwurf; du findest ihn in der Fertigung und änderst ihn dort."),
        );
        return Ok(());
    }
    let body: Vec<Value> = lines
        .iter()
        .map(|(part, _, pieces)| {
            let mut line = json!({"sku": part, "pieces": pieces});
            // An assembly is built from its own list: the released one, else its draft.
            if let Some(revision) = pin(&versions(part)) {
                line["revision"] = json!(revision);
            }
            line
        })
        .collect();
    let list = |piece: &str| -> String {
        lines
            .iter()
            .map(|(part, name, pieces)| format!("{pieces} {piece} {part} {name}"))
            .collect::<Vec<_>>()
            .join("; ")
    };
    run.say(
        format!(
            "Create the draft bill of materials of {sku} {name}: {}.",
            list("pcs")
        ),
        format!(
            "Stücklistenentwurf für {sku} {name} anlegen: {}.",
            list("Stück")
        ),
    );
    run.say(
        "It is not released; you do that in Manufacturing after checking it.".into(),
        "Freigegeben ist sie damit nicht; das machst du nach der Prüfung in der Fertigung.".into(),
    );
    run.prepared = Some(Prepared {
        kind: Kind::BillOfMaterials,
        path: "/v1/manufacturing/boms".into(),
        body: json!({"sku": sku, "lines": body}),
        summary: String::new(),
        details: json!({
            "article": {"sku": sku, "name": name},
            "lines": lines
                .iter()
                .map(|(sku, name, pieces)| json!({
                    "sku": sku, "name": name,
                    "quantity": {"value": pieces.to_string(), "unit": "EA"},
                }))
                .collect::<Vec<_>>(),
        }),
    });
    Ok(())
}

/// The version a line names of an assembly: what applies today, else the draft.
pub(super) fn pin(versions: &[Value]) -> Option<&str> {
    versions
        .iter()
        .find(|row| row["status"] == "released" && row["effective"] == true)
        .or_else(|| versions.iter().find(|row| row["status"] == "draft"))
        .and_then(|row| text(&row["revision"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_names_the_released_version_of_an_assembly_before_its_draft() {
        let row = |revision: &str, status: &str, effective: bool| json!({"revision": revision, "status": status, "effective": effective});
        let (old, new) = (
            row("v1.0", "released", false),
            row("v1.1", "released", true),
        );
        let draft = row("draft", "draft", false);
        assert_eq!(pin(&[old, draft.clone(), new]), Some("v1.1"));
        assert_eq!(pin(&[draft]), Some("draft"));
        assert_eq!(pin(&[]), None);
    }
}
