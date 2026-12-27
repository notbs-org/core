//! A parts list somebody has on paper or in a file against the records: which articles exist, which
//! are missing, and where it differs from the assembly's bill of materials. It only reads.
use super::{
    actions::{self, Item, Wanted},
    papers, parts_list,
    process::{Run, text},
    tools::Tool,
};
use crate::workspace::owner::Owner;
use axum::http::StatusCode;
use serde_json::{Map, Value, json};

pub(super) const TOOL: &str = "compare_parts_list";
pub(super) const PURPOSE: &str = "Compares a parts list with the records without changing \
    anything: which articles exist, which are missing or unclear, and with an assembly also what \
    differs from its bill of materials. Use it before preparing articles or a bill of materials.";

/// What the comparison is about, from arguments its schema describes.
pub(super) struct Asked {
    assembly: Option<String>,
    lines: Vec<Wanted>,
}

pub(super) fn asked(arguments: &Map<String, Value>) -> Option<Asked> {
    super::program::parts(arguments).map(|(assembly, lines)| Asked { assembly, lines })
}

struct Part {
    sku: String,
    name: String,
    pieces: u64,
}

pub(super) async fn compare(run: &mut Run<'_>, asked: Asked) -> Result<Value, StatusCode> {
    let mut missing = Vec::new();
    let mut unclear = Vec::new();
    let mut parts: Vec<Part> = Vec::new();
    for (pieces, item) in asked.lines.into_iter().map(Wanted::parts) {
        let Item::Text(said) = &item;
        let said = said.clone();
        if let Some((sku, name)) = actions::article(run, item).await? {
            match parts.iter_mut().find(|part| part.sku == sku) {
                Some(part) => part.pieces += u64::from(pieces),
                None => parts.push(Part {
                    sku,
                    name,
                    pieces: pieces.into(),
                }),
            }
            continue;
        }
        // The list may carry the supplier's number or a part of the name.
        run.sentences.clear();
        run.candidates.clear();
        let (_, found) = run
            .read(Tool::ArticleSearch, json!({"query": said, "limit": 5}))
            .await?;
        let alike: Vec<Value> = found["matches"]
            .as_array()
            .into_iter()
            .flatten()
            .take(5)
            .map(|row| json!({"sku": row["sku"], "name": row["name"]}))
            .collect();
        if alike.is_empty() {
            missing.push(json!({"article": said, "quantity": pieces}));
        } else {
            unclear.push(json!({"article": said, "quantity": pieces, "could_be": alike}));
        }
    }
    let mut result = json!({
        "found": parts
            .iter()
            .map(|part| json!({"sku": part.sku, "name": part.name, "quantity": part.pieces}))
            .collect::<Vec<_>>(),
        "missing": missing,
        "unclear": unclear,
    });
    if let Some(assembly) = asked.assembly {
        result["bill_of_materials"] = with_bom(run, assembly, &parts).await?;
    }
    Ok(result)
}

async fn with_bom(
    run: &mut Run<'_>,
    assembly: String,
    parts: &[Part],
) -> Result<Value, StatusCode> {
    let Some((sku, name)) = actions::article(run, Item::Text(assembly.clone())).await? else {
        run.sentences.clear();
        run.candidates.clear();
        return Ok(json!({"assembly": assembly, "state": "no such article"}));
    };
    let about = |state: &str| json!({"assembly": sku, "name": name, "state": state});
    let path = format!("/v1/manufacturing/bom-articles?skus={sku}");
    let page = match papers::get(run, Owner::Manufacturing, path, "bom_articles").await {
        Ok(page) => page,
        Err(StatusCode::FORBIDDEN) => return Ok(about("the person may not read it")),
        Err(status) => return Err(status),
    };
    let versions = page["items"][0]["revisions"].as_array().cloned();
    let versions = versions.unwrap_or_default();
    let Some(version) = parts_list::pin(&versions) else {
        return Ok(about("it has none yet"));
    };
    let path = format!("/v1/manufacturing/boms/{sku}/{version}");
    let bom = papers::get(run, Owner::Manufacturing, path, "bom_lines").await?;
    let lines: Vec<Part> = bom["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|line| {
            Some(Part {
                sku: text(&line["sku"])?.to_owned(),
                name: text(&line["name"]).unwrap_or_default().to_owned(),
                pieces: line["pieces"].as_u64()?,
            })
        })
        .collect();
    let mut compared = differences(parts, &lines);
    compared["assembly"] = json!(sku);
    compared["name"] = json!(name);
    compared["version"] = json!(version);
    Ok(compared)
}

fn differences(parts: &[Part], lines: &[Part]) -> Value {
    let named = |part: &Part| json!({"sku": part.sku, "name": part.name, "quantity": part.pieces});
    let without = |these: &[Part], those: &[Part]| -> Vec<Value> {
        these
            .iter()
            .filter(|part| !those.iter().any(|other| other.sku == part.sku))
            .map(named)
            .collect()
    };
    let mut other = Vec::new();
    let mut same = 0;
    for part in parts {
        match lines.iter().find(|line| line.sku == part.sku) {
            Some(line) if line.pieces == part.pieces => same += 1,
            Some(line) => other.push(json!({
                "sku": part.sku, "name": part.name,
                "quantity": part.pieces, "in_bill_of_materials": line.pieces,
            })),
            None => {}
        }
    }
    json!({
        "same": same,
        "other_quantity": other,
        "only_in_the_list": without(parts, lines),
        "only_in_the_bill_of_materials": without(lines, parts),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_is_compared_line_by_line() {
        let part = |sku: &str, pieces| Part {
            sku: sku.into(),
            name: sku.to_lowercase(),
            pieces,
        };
        let paper = [part("A-1", 4), part("B-1", 2), part("C-1", 1)];
        let known = [part("A-1", 4), part("B-1", 3), part("D-1", 7)];
        let result = differences(&paper, &known);
        assert_eq!(result["same"], 1);
        assert_eq!(result["other_quantity"][0]["quantity"], 2);
        assert_eq!(result["other_quantity"][0]["in_bill_of_materials"], 3);
        assert_eq!(result["only_in_the_list"][0]["sku"], "C-1");
        assert_eq!(result["only_in_the_bill_of_materials"][0]["sku"], "D-1");
    }
}
