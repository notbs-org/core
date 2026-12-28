//! A bill of materials as a file: the whole tree, one row per position.
use nabs_table_export::{Cell, Language, Record, Table, label};
use serde_json::Value;

pub(crate) static RECORDS: &[Record] = &[Record {
    path: "/v1/manufacturing/explosions",
    permission: crate::PLAN_READ,
    table: tree,
}];

fn text(value: &Value, pointer: &str) -> String {
    match value.pointer(pointer) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

fn walk(nodes: &Value, position: &str, language: Language, rows: &mut Vec<Vec<Cell>>) {
    for (index, node) in nodes.as_array().into_iter().flatten().enumerate() {
        let position = match position {
            "" => (index + 1).to_string(),
            above => format!("{above}.{}", index + 1),
        };
        rows.push(vec![
            Cell::text(&position),
            Cell::Number(text(node, "/level")),
            Cell::text(text(node, "/sku")),
            Cell::text(text(node, "/revision")),
            Cell::text(text(node, "/name")),
            Cell::text(language.say(match text(node, "/kind").as_str() {
                "assembly" => label("Assembly", "Baugruppe"),
                _ => label("Part", "Teil"),
            })),
            Cell::Number(text(node, "/quantity_per_parent/value")),
            Cell::Number(text(node, "/quantity")),
            Cell::text(match text(node, "/unit").as_str() {
                "EA" => language.say(label("EA", "Stk.")).to_owned(),
                unit => unit.to_owned(),
            }),
            Cell::Money(text(node, "/unit_price/amount")),
            Cell::Number(text(node, "/unit_price/per/value")),
            Cell::Money(text(node, "/cost/amount")),
            Cell::text(text(node, "/cost/currency")),
        ]);
        walk(&node["children"], &position, language, rows);
    }
}

fn tree(explosion: &Value, language: Language) -> Option<Table> {
    /// The columns with prices; the answer has them only on request and with the permission.
    const PRICES: usize = 4;
    let mut rows = Vec::new();
    walk(explosion.get("tree")?, "", language, &mut rows);
    let mut header: Vec<String> = [
        ("Position", "Position"),
        ("Level", "Ebene"),
        ("Article no.", "Artikelnummer"),
        ("Version", "Version"),
        ("Name", "Bezeichnung"),
        ("Kind", "Art"),
        ("Per assembly", "Je Baugruppe"),
        ("Total", "Gesamt"),
        ("Unit", "Einheit"),
        ("Purchase price", "Einkaufspreis"),
        ("Price per", "Preis je"),
        ("Cost", "Kosten"),
        ("Currency", "Währung"),
    ]
    .map(|(en, de)| language.say(label(en, de)).to_owned())
    .to_vec();
    if explosion.get("cost").is_none() {
        header.truncate(header.len() - PRICES);
        for row in &mut rows {
            row.truncate(row.len() - PRICES);
        }
    }
    Some(Table {
        name: format!(
            "{} {} {} x{}",
            language.say(label("Bill of materials", "Stückliste")),
            text(explosion, "/root/sku"),
            text(explosion, "/root/revision"),
            text(explosion, "/quantity")
        ),
        notes: Vec::new(),
        header,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_position_has_a_row_and_prices_only_where_the_answer_has_them() {
        let node = |sku: &str, level: u32, children: Value| {
            json!({"sku": sku, "name": sku, "kind": "component", "level": level, "path": sku,
                "pieces_per_parent": 2, "quantity_per_parent": {"value": "2", "unit": "EA"}, "quantity": "4", "unit": "EA", "children": children})
        };
        let mut explosion = json!({"root": {"sku": "M", "revision": "A"}, "quantity": "2",
            "tree": [node("A", 1, json!([node("B", 2, json!([]))])), node("C", 1, json!([]))]});
        let table = tree(&explosion, Language::De).unwrap();
        let positions: Vec<&Cell> = table.rows.iter().map(|row| &row[0]).collect();
        assert_eq!(
            positions,
            [&Cell::text("1"), &Cell::text("1.1"), &Cell::text("2")]
        );
        assert_eq!((table.header.len(), table.rows[0].len()), (9, 9));
        explosion["cost"] = json!({"priced": 0});
        assert_eq!(tree(&explosion, Language::De).unwrap().header.len(), 13);
    }
}
