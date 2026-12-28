//! Purchase orders, supplier invoices and the missing parts of a build as files.
use nabs_table_export::{
    Cell, Column, Label, Language, List, Paging, Record, Show, Table, column, key, label, sparse,
};
use serde_json::Value;

const ORDER: &[(&str, Label)] = &[
    ("draft", label("Draft", "Entwurf")),
    ("issued", label("Issued", "Ausgelöst")),
    (
        "partly_received",
        label("Partly received", "Teilweise eingegangen"),
    ),
    ("received", label("Received", "Eingegangen")),
    ("cancelled", label("Cancelled", "Storniert")),
];
const INVOICE: &[(&str, Label)] = &[
    ("matched", label("Matches order", "Passt zur Bestellung")),
    ("exception", label("Deviations", "Abweichungen")),
    ("approved", label("Approved", "Freigegeben")),
    ("disputed", label("Disputed", "Beanstandet")),
    ("paid", label("Paid", "Bezahlt")),
];
const PAGES: Paging = Paging::Query {
    after: "after",
    next: "next_cursor",
};

pub(crate) static LISTS: &[List] = &[
    List {
        path: "/v1/procurement/order-purchase-orders",
        name: label("Purchase orders", "Bestellungen"),
        permission: "procurement.purchase-order.read",
        paging: PAGES,
        items: "items",
        page: Some(50),
        search: &[],
        // Ordered and not all here yet.
        filters: &[("open", |item, wanted| {
            let open = item["state"] == "issued" || item["state"] == "partly_received";
            open == (wanted == "true")
        })],
        columns: ORDERS,
    },
    List {
        path: "/v1/procurement/supplier-invoices",
        name: label("Supplier invoices", "Eingangsrechnungen"),
        permission: "procurement.supplier-invoice.read",
        paging: PAGES,
        items: "items",
        page: Some(50),
        search: &[
            "/invoice/number",
            "/invoice/seller/name",
            "/check/purchase_order/purchase_order_number",
            "/invoice/order_reference",
        ],
        filters: &[
            ("overdue", |item, wanted| {
                item["overdue"].as_bool() == Some(wanted == "true")
            }),
            // Waiting for a decision.
            ("to_check", |item, wanted| {
                let waits = item["status"] == "matched" || item["status"] == "exception";
                waits == (wanted == "true")
            }),
        ],
        columns: INVOICES,
    },
];

pub(crate) static RECORDS: &[Record] = &[Record {
    path: "/v1/procurement/material-needs",
    permission: "procurement.purchase-order.read",
    table: missing,
}];

/// What is neither in stock nor on any purchase order, with the supplier it would be bought from.
fn missing(needs: &Value, language: Language) -> Option<Table> {
    const PARTS: &[Column] = &[
        key("part", "Article no.", "Artikelnummer", Show::Text("/sku")),
        key(
            "part",
            "Revision",
            "Revision",
            Show::Text("/product_revision"),
        ),
        key("part", "Name", "Bezeichnung", Show::Text("/name")),
        key("part", "Needed", "Benötigt", Show::Number("/needed/value")),
        key(
            "part",
            "In stock",
            "Auf Lager",
            Show::Number("/in_stock/value"),
        ),
        key(
            "part",
            "On order",
            "Bestellt",
            Show::Number("/on_order/value"),
        ),
        key(
            "part",
            "In draft",
            "Im Entwurf",
            Show::Number("/drafted/value"),
        ),
        key("part", "Missing", "Fehlt", Show::Number("/missing/value")),
        key(
            "part",
            "Supplier no.",
            "Lieferantennummer",
            Show::Text("/supplier/code"),
        ),
        key(
            "part",
            "Supplier",
            "Lieferant",
            Show::Text("/supplier/name"),
        ),
        key("part", "Unit", "Einheit", Show::Text("/needed/unit")),
    ];
    let orders = needs["purchase_orders"].as_array()?;
    let mut parts: Vec<Value> = needs["purchases"]
        .as_array()?
        .iter()
        .filter(|part| part["missing"]["value"] != "0")
        .cloned()
        .collect();
    for part in &mut parts {
        let from = orders.iter().find(|order| {
            let lines = order["lines"].as_array().into_iter().flatten();
            lines.into_iter().any(|line| line["sku"] == part["sku"])
        });
        if let Some(from) = from {
            part["supplier"] = from["supplier"].clone();
        }
    }
    let columns: Vec<&Column> = PARTS.iter().collect();
    let mut table = nabs_table_export::table(
        label("Missing parts", "Fehlende Teile"),
        &columns,
        &parts,
        language,
    );
    let asked = |name: &str| needs[name].as_str().unwrap_or_default().to_owned();
    table.name = format!(
        "{} {} {} x{}",
        table.name,
        asked("sku"),
        asked("product_revision"),
        count(&needs["quantity"])
    );
    Some(table)
}

const ORDERS: &[Column] = &[
    key(
        "number",
        "Purchase order",
        "Bestellung",
        Show::Text("/purchase_order_number"),
    ),
    key(
        "supplier",
        "Supplier no.",
        "Lieferantennummer",
        Show::Text("/supplier/code"),
    ),
    column(
        "supplier",
        "Supplier",
        "Lieferant",
        Show::Text("/supplier/name"),
    ),
    column(
        "number",
        "Articles",
        "Artikel",
        Show::Of(|item, _| {
            let lines = item["lines"].as_array().into_iter().flatten();
            Cell::text(
                lines
                    .map(|line| {
                        let what = line["sku"]
                            .as_str()
                            .or(line["name"].as_str())
                            .unwrap_or_default();
                        format!("{} × {what}", count(&line["quantity"]))
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        }),
    ),
    column(
        "number",
        "Ordered on",
        "Bestellt am",
        Show::Date("/issued_at"),
    ),
    column(
        "expected",
        "Expected on",
        "Erwartet am",
        Show::Date("/due_date"),
    ),
    sparse(column(
        "total",
        "Total (net)",
        "Bestellsumme netto",
        Show::Money("/total"),
    )),
    column("total", "Currency", "Währung", Show::Text("/currency")),
    column("state", "Status", "Status", Show::Word("/state", ORDER)),
    column("tags", "Tags", "Tags", Show::Texts("/tags")),
];

/// `{"value": "2", "unit": "EA"}` or the bare number; a measure keeps its unit, "2.35 M".
fn count(quantity: &Value) -> String {
    let unit = quantity["unit"].as_str();
    if let Some(unit) = unit.filter(|unit| *unit != procurement::values::count_unit()) {
        let value = quantity["value"].as_str().unwrap_or_default();
        return format!("{value} {unit}");
    }
    match quantity.get("value").unwrap_or(quantity) {
        Value::String(value) => value.clone(),
        value => value.to_string(),
    }
}

/// A total of the invoice. What a credit note gives back is negative, as in the open items, so
/// the column adds up.
fn owed(item: &Value, total: &str) -> Cell {
    let invoice = &item["invoice"];
    let Some(amount) = invoice["totals"][total].as_str() else {
        return Cell::Empty;
    };
    Cell::Money(if invoice["kind"] == "credit_note" {
        format!("-{}", amount.trim_start_matches('-'))
    } else {
        amount.to_owned()
    })
}

const INVOICES: &[Column] = &[
    key(
        "number",
        "Invoice",
        "Rechnung",
        Show::Text("/invoice/number"),
    ),
    key(
        "seller",
        "Supplier no.",
        "Lieferantennummer",
        Show::Text("/check/purchase_order/supplier/code"),
    ),
    column(
        "seller",
        "Supplier",
        "Lieferant",
        Show::Text("/invoice/seller/name"),
    ),
    column(
        "seller",
        "VAT ID",
        "USt-IdNr.",
        Show::Text("/invoice/seller/vat_id"),
    ),
    key(
        "order",
        "Purchase order",
        "Bestellung",
        Show::Of(|item, _| {
            let number = item.pointer("/check/purchase_order/purchase_order_number");
            let number = number.or(item.pointer("/invoice/order_reference"));
            Cell::text(number.and_then(Value::as_str).unwrap_or_default())
        }),
    ),
    column("issued", "Date", "Datum", Show::Date("/invoice/issue_date")),
    column("due", "Due", "Fällig am", Show::Date("/invoice/due_date")),
    column(
        "gross",
        "Net",
        "Netto",
        Show::Of(|item, _| owed(item, "net")),
    ),
    column(
        "gross",
        "Total",
        "Rechnungsbetrag",
        Show::Of(|item, _| owed(item, "gross")),
    ),
    column(
        "gross",
        "Currency",
        "Währung",
        Show::Text("/invoice/currency"),
    ),
    column("status", "Status", "Status", Show::Word("/status", INVOICE)),
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_credit_note_lowers_the_sum_of_the_invoices() {
        let columns: Vec<&Column> = INVOICES.iter().collect();
        let gross = |kind: &str| {
            let item = json!({"invoice": {"kind": kind, "totals": {"net": "100", "gross": "119"}}});
            let table = nabs_table_export::table(
                label("Supplier invoices", "Eingangsrechnungen"),
                &columns,
                &[item],
                Language::En,
            );
            let at = |name| {
                table
                    .header
                    .iter()
                    .position(|heading| heading == name)
                    .unwrap()
            };
            [
                table.rows[0][at("Net")].clone(),
                table.rows[0][at("Total")].clone(),
            ]
        };
        let money = |text: &str| Cell::Money(text.to_owned());
        assert_eq!(gross("invoice"), [money("100"), money("119")]);
        assert_eq!(gross("credit_note"), [money("-100"), money("-119")]);
    }

    #[test]
    fn only_missing_parts_are_listed_with_their_supplier() {
        let pieces = |value: &str| json!({"value": value, "unit": "EA"});
        let part = |sku: &str, missing: &str| {
            json!({"sku": sku, "product_revision": null, "name": sku, "built": false,
                "needed": pieces("4"), "in_stock": pieces("1"), "on_order": pieces("0"),
                "drafted": pieces("0"),
                "missing": pieces(missing)})
        };
        let needs = json!({"sku": "M", "product_revision": "A", "quantity": pieces("2"),
            "purchases": [part("A", "3"), part("B", "0"), part("C", "3")],
            "purchase_orders": [{"supplier": {"code": "L-1", "name": "Lieferant"},
                "lines": [{"sku": "A"}]}]});
        let table = missing(&needs, Language::De).unwrap();
        assert_eq!(table.name, "Fehlende Teile M A x2");
        assert_eq!(count(&json!({"value": "2.35", "unit": "M"})), "2.35 M");
        assert_eq!(count(&pieces("4")), "4");
        assert_eq!(table.rows.len(), 2);
        assert_eq!(table.rows[0][8], Cell::text("L-1"));
        assert_eq!(
            (&table.rows[1][0], &table.rows[1][8]),
            (&Cell::text("C"), &Cell::Empty)
        );
    }
}
