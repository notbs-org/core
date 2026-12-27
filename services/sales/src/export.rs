//! The tables of Sales as files. Every export reads the list or record it belongs to, so it
//! needs the same permission and shows the same facts.
use nabs_table_export::{
    Cell, Column, Label, Language, List, Paging, Record, Show, Table, column, key, label, sparse,
};
use serde_json::Value;

const QUOTATION: &[(&str, Label)] = &[
    ("draft", label("Draft", "Entwurf")),
    ("in_work", label("In work", "In Arbeit")),
    ("offered", label("Offer written", "Angebot erzeugt")),
    ("issued", label("Issued", "Ausgegeben")),
    ("accepted", label("Accepted", "Angenommen")),
    ("declined", label("Declined", "Abgelehnt")),
    ("expired", label("Expired", "Abgelaufen")),
    ("replaced", label("Replaced", "Ersetzt")),
];
const ORDER: &[(&str, Label)] = &[
    ("draft", label("Draft", "Entwurf")),
    ("confirmed", label("Confirmed", "Bestätigt")),
    ("cancelled", label("Cancelled", "Storniert")),
];
const SHIPPING: &[(&str, Label)] = &[
    (
        "not_shipped",
        label("Not delivered yet", "Noch nicht ausgeliefert"),
    ),
    (
        "partly_shipped",
        label("Partly delivered", "Teilweise ausgeliefert"),
    ),
    ("shipped", label("Delivered", "Ausgeliefert")),
];
const INVOICE: &[(&str, Label)] = &[
    ("open", label("Open", "Offen")),
    ("partly_paid", label("Partly paid", "Teilweise bezahlt")),
    ("overdue", label("Overdue", "Überfällig")),
    ("paid", label("Paid", "Bezahlt")),
    ("cancelled", label("Cancelled", "Storniert")),
];

fn text(value: &Value, pointer: &str) -> String {
    match value.pointer(pointer) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

/// `2 × MCH-1001 Fräsmaschine, 8 × Inbetriebnahme`: what the lines sell.
fn sold(lines: Option<&Value>) -> Cell {
    let lines = lines.and_then(Value::as_array).into_iter().flatten();
    Cell::text(
        lines
            .map(|line| {
                let what = [text(line, "/sku"), text(line, "/name")]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("{} × {what}", text(line, "/quantity/value"))
            })
            .collect::<Vec<_>>()
            .join(", "),
    )
}

/// Whether the amounts of an offer are net or include VAT.
fn prices(offer: Option<&Value>, language: Language) -> Cell {
    let gross = offer.is_some_and(gross);
    Cell::text(language.say(if gross {
        label("incl. VAT", "inkl. USt.")
    } else {
        label("net", "netto")
    }))
}

fn gross(offer: &Value) -> bool {
    offer["prices_include_vat"] == true
}

/// Whether the customer still waits for goods or services: confirmed and not all delivered.
fn open(item: &Value, wanted: &str) -> bool {
    let open = item.pointer("/order/status").and_then(Value::as_str) == Some("confirmed")
        && item
            .pointer("/order/fulfillment/status")
            .and_then(Value::as_str)
            != Some("shipped");
    open == (wanted == "true")
}

const PAGES: Paging = Paging::Query {
    after: "after",
    next: "next_after",
};

pub(crate) static LISTS: &[List] = &[
    List {
        path: "/v1/sales/quotations",
        name: label("Quotations", "Angebote"),
        permission: crate::quotation::READ,
        paging: PAGES,
        items: "items",
        page: Some(50),
        search: &[
            "/quotation_number",
            "/offer/customer/code",
            "/offer/customer/name",
            "/offer/subject",
            "/offer/lines/*/sku",
            "/offer/lines/*/name",
        ],
        filters: &[
            ("status", |item, value| item["status"] == value),
            // Still open and valid at most until this day.
            ("valid_through_until", |item, value| {
                item["status"] == "issued"
                    && item["valid_through"]
                        .as_str()
                        .is_some_and(|day| day <= value)
            }),
        ],
        columns: QUOTATIONS,
    },
    List {
        path: "/v1/sales/calculations",
        name: label("Calculations internal", "Kalkulationen intern"),
        permission: crate::calculation::READ,
        paging: Paging::Offset,
        items: "items",
        page: Some(50),
        search: &[],
        filters: &[],
        columns: CALCULATIONS,
    },
    List {
        path: "/v1/sales/order-directory/combined",
        name: label("Orders", "Aufträge"),
        permission: crate::READ,
        paging: PAGES,
        items: "items",
        page: Some(50),
        search: &[],
        filters: &[("open", open)],
        columns: ORDERS,
    },
    List {
        path: "/v1/sales/invoices",
        name: label("Invoices", "Rechnungen"),
        permission: crate::invoice::VIEW,
        paging: PAGES,
        items: "items",
        page: Some(50),
        search: &["/invoice_number", "/customer"],
        filters: &[],
        columns: INVOICES,
    },
];

const QUOTATIONS: &[Column] = &[
    key(
        "number",
        "Quotation",
        "Angebot",
        Show::Text("/quotation_number"),
    ),
    key("number", "Version", "Version", Show::Number("/version")),
    key(
        "customer",
        "Customer no.",
        "Kundennummer",
        Show::Text("/offer/customer/code"),
    ),
    column(
        "customer",
        "Customer",
        "Kunde",
        Show::Text("/offer/customer/name"),
    ),
    column(
        "customer",
        "Subject",
        "Betreff",
        Show::Text("/offer/subject"),
    ),
    column(
        "product",
        "Articles",
        "Artikel",
        Show::Of(|item, _| sold(item.pointer("/offer/lines"))),
    ),
    column(
        "total",
        "Total",
        "Angebotssumme",
        Show::Money("/offer/total"),
    ),
    column(
        "total",
        "Prices",
        "Preise",
        Show::Of(|item, language| prices(item.get("offer"), language)),
    ),
    column(
        "total",
        "Currency",
        "Währung",
        Show::Text("/offer/total/currency"),
    ),
    column(
        "valid",
        "Valid until",
        "Gültig bis",
        Show::Date("/valid_through"),
    ),
    column(
        "status",
        "Status",
        "Status",
        Show::Word("/status", QUOTATION),
    ),
    column("tags", "Tags", "Tags", Show::Texts("/tags")),
];

const CALCULATIONS: &[Column] = &[
    key(
        "number",
        "Quotation",
        "Angebot",
        Show::Text("/quotation_number"),
    ),
    key("number", "Version", "Version", Show::Number("/version")),
    key("number", "Subject", "Betreff", Show::Text("/subject")),
    key(
        "customer",
        "Customer no.",
        "Kundennummer",
        Show::Text("/customer/code"),
    ),
    column(
        "customer",
        "Customer",
        "Kunde",
        Show::Text("/customer/name"),
    ),
    column("price", "Price (net)", "Preis netto", Show::Money("/price")),
    column(
        "price",
        "Currency",
        "Währung",
        Show::Text("/price/currency"),
    ),
    column("margin", "Margin", "Marge", Show::Money("/margin")),
    column(
        "margin",
        "Margin in percent",
        "Marge in Prozent",
        Show::Number("/margin_percent"),
    ),
    column(
        "status",
        "Status",
        "Status",
        Show::Word("/status", QUOTATION),
    ),
    column(
        "changed",
        "Changed on",
        "Geändert am",
        Show::Date("/updated_at"),
    ),
];

const ORDERS: &[Column] = &[
    key("order", "Order", "Auftrag", Show::Text("/order_number")),
    key(
        "customer",
        "Customer no.",
        "Kundennummer",
        Show::Text("/order/customer/code"),
    ),
    column(
        "customer",
        "Customer",
        "Kunde",
        Show::Text("/order/customer/name"),
    ),
    column(
        "product",
        "Articles",
        "Artikel",
        Show::Of(|item, _| {
            // Orders with partial delivery keep their lines beside the revision.
            sold(
                item.pointer("/order/lines")
                    .or(item.pointer("/order/offer/lines")),
            )
        }),
    ),
    column(
        "total",
        "Total",
        "Auftragssumme",
        Show::Money("/order/total"),
    ),
    column(
        "total",
        "Prices",
        "Preise",
        Show::Of(|item, language| prices(item.get("order"), language)),
    ),
    column(
        "total",
        "Currency",
        "Währung",
        Show::Text("/order/total/currency"),
    ),
    column(
        "status",
        "Status",
        "Status",
        Show::Word("/order/status", ORDER),
    ),
    column(
        "status",
        "Delivery",
        "Lieferung",
        Show::Word("/order/fulfillment/status", SHIPPING),
    ),
    column(
        "status",
        "Delivery date",
        "Liefertermin",
        Show::Date("/order/delivery_date"),
    ),
    column("tags", "Tags", "Tags", Show::Texts("/order/tags")),
    key(
        "order",
        "Quotation",
        "Angebot",
        Show::Text("/order/source_quotation/quotation_number"),
    ),
];

const INVOICES: &[Column] = &[
    key(
        "number",
        "Invoice",
        "Rechnung",
        Show::Text("/invoice_number"),
    ),
    key("number", "Order", "Auftrag", Show::Text("/order_number")),
    column("customer", "Customer", "Kunde", Show::Text("/customer")),
    column("number", "Date", "Datum", Show::Date("/issued_at")),
    column("due", "Due", "Fällig am", Show::Date("/due_date")),
    column("total", "Net", "Netto", Show::Money("/net")),
    column("total", "Total", "Rechnungsbetrag", Show::Money("/total")),
    column(
        "remaining",
        "To pay",
        "Offener Betrag",
        Show::Money("/remaining"),
    ),
    sparse(column(
        "total",
        "Credited",
        "Gutgeschrieben",
        Show::Money("/credited"),
    )),
    column(
        "total",
        "Currency",
        "Währung",
        Show::Text("/total/currency"),
    ),
    column("status", "Status", "Status", Show::Word("/status", INVOICE)),
];

pub(crate) static RECORDS: &[Record] = &[
    Record {
        path: "/v1/sales/quotations/{id}/versions/{version}",
        permission: crate::quotation::READ,
        table: quotation,
    },
    Record {
        path: "/v1/sales/quotations/{id}/calculation",
        permission: crate::calculation::READ,
        table: calculation,
    },
];

fn unit(code: &str, language: Language) -> Cell {
    Cell::text(match code {
        "EA" => language.say(label("EA", "Stk.")),
        "H" => language.say(label("h", "Std.")),
        "LS" => language.say(label("flat rate", "pauschal")),
        other => other,
    })
}

/// A quotation as the customer reads it: its lines and sums, nothing internal.
fn quotation(version: &Value, language: Language) -> Option<Table> {
    let say = |en, de| language.say(label(en, de));
    let offer = version.get("offer")?;
    let number = text(version, "/quotation_number");
    let number = if number.is_empty() {
        say("Quotation draft", "Angebotsentwurf").to_owned()
    } else {
        format!("{number}-v{}", text(version, "/version"))
    };
    let money = |value: &Value, pointer: &str| Cell::Money(text(value, pointer));
    let mut rows: Vec<Vec<Cell>> = offer["lines"]
        .as_array()?
        .iter()
        .enumerate()
        .map(|(index, line)| {
            vec![
                Cell::Number((index + 1).to_string()),
                Cell::text(text(line, "/sku")),
                Cell::text(text(line, "/product_revision")),
                Cell::text(text(line, "/name")),
                Cell::text(text(line, "/text")),
                Cell::Number(text(line, "/quantity/value")),
                unit(&text(line, "/quantity/unit"), language),
                money(line, "/unit_price/amount"),
                Cell::Number(text(line, "/unit_price/per/value")),
                Cell::Number(text(line, "/discount_percent")),
                money(line, "/net/amount"),
                Cell::text(text(line, "/net/currency")),
            ]
        })
        .collect();
    let mut sum = |name: &str, percent: Cell, pointer: &str| {
        let mut row = vec![Cell::Empty; 12];
        row[3] = Cell::text(name);
        row[9] = percent;
        row[10] = money(offer, pointer);
        row[11] = Cell::text(text(offer, "/total/currency"));
        rows.push(row);
    };
    if offer.get("discount").is_some() {
        sum(
            say("Subtotal", "Zwischensumme"),
            Cell::Empty,
            "/subtotal/amount",
        );
        let percent = Cell::Number(text(offer, "/discount/percent"));
        let taken = "/discount/amount/amount";
        sum(say("Discount", "Rabatt"), percent, taken);
    }
    sum(
        if gross(offer) {
            say("Total incl. VAT", "Summe inkl. USt.")
        } else {
            say("Total (net)", "Summe netto")
        },
        Cell::Empty,
        "/total/amount",
    );
    Some(Table {
        name: number,
        notes: Vec::new(),
        header: [
            ("Pos.", "Pos."),
            ("Article no.", "Artikelnummer"),
            ("Revision", "Revision"),
            ("Name", "Bezeichnung"),
            ("Text", "Text"),
            ("Quantity", "Menge"),
            ("Unit", "Einheit"),
            ("Unit price", "Einzelpreis"),
            ("Price per", "Preis je"),
            ("Discount %", "Rabatt %"),
            if gross(offer) {
                ("Amount incl. VAT", "Betrag inkl. USt.")
            } else {
                ("Net", "Netto")
            },
            ("Currency", "Währung"),
        ]
        .map(|(en, de)| say(en, de).to_owned())
        .to_vec(),
        rows,
    })
}

/// The internal calculation: every package with its cost lines and surcharges, the costs of the
/// whole project and what it comes to.
fn calculation(saved: &Value, language: Language) -> Option<Table> {
    const WIDTH: usize = 12;
    let say = |en, de| language.say(label(en, de)).to_owned();
    let money = |value: &Value, pointer: &str| match text(value, pointer) {
        amount if amount.is_empty() => Cell::Empty,
        amount => Cell::Money(amount),
    };
    let cost = |package: &str, cost: &Value| {
        vec![
            Cell::text(package),
            Cell::text(match text(cost, "/kind").as_str() {
                "material" => say("Material", "Material"),
                "labour" => say("Labour", "Arbeit"),
                _ => say("Other", "Sonstiges"),
            }),
            Cell::text(text(cost, "/name")),
            Cell::text(text(cost, "/sku")),
            Cell::text(text(cost, "/bom_revision")),
            Cell::Number(text(cost, "/quantity/value")),
            unit(&text(cost, "/quantity/unit"), language),
            [
                text(cost, "/cost_rate/amount"),
                text(cost, "/source/cost_rate/amount"),
            ]
            .into_iter()
            .find(|rate| !rate.is_empty())
            .map_or(Cell::Empty, Cell::Money),
            money(cost, "/cost/amount"),
            [
                text(cost, "/charge_rate/amount"),
                text(cost, "/source/charge_rate/amount"),
            ]
            .into_iter()
            .find(|rate| !rate.is_empty())
            .map_or(Cell::Empty, Cell::Money),
            money(cost, "/value/amount"),
            Cell::text(text(cost, "/note")),
        ]
    };
    let sum = |package: &str, kind: String, name: String, cost: Cell, value: Cell| {
        let mut row = vec![Cell::Empty; WIDTH];
        row[0] = Cell::text(package);
        row[1] = Cell::text(kind);
        row[2] = Cell::text(name);
        row[8] = cost;
        row[10] = value;
        row
    };
    let list = |pointer: &str| saved.pointer(pointer).and_then(Value::as_array);
    let surcharge = || say("Surcharge", "Aufschlag");
    let mut rows = Vec::new();
    for package in list("/packages")? {
        let title = text(package, "/title");
        for line in package["costs"].as_array().into_iter().flatten() {
            rows.push(cost(&title, line));
        }
        for (name, pointer) in [
            (
                say("Material markup", "Materialaufschlag"),
                "/figures/markup/amount",
            ),
            (
                say("Share of the project", "Anteil Projekt"),
                "/figures/shared/amount",
            ),
            (say("Reserve", "Reserve"), "/figures/reserve/amount"),
        ] {
            let amount = text(package, pointer);
            if !amount.trim_matches(['0', '.']).is_empty() {
                rows.push(sum(
                    &title,
                    surcharge(),
                    name,
                    Cell::Empty,
                    Cell::Money(amount),
                ));
            }
        }
        rows.push(sum(
            &title,
            say("Package", "Paket"),
            say("Price of the package", "Preis des Pakets"),
            money(package, "/figures/cost/amount"),
            money(package, "/figures/price/amount"),
        ));
    }
    let project = say("Whole project", "Ganzes Projekt");
    for line in list("/shared").into_iter().flatten() {
        rows.push(cost(&project, line));
    }
    let percent = |pointer: &str| {
        let value = text(saved, pointer);
        match language {
            Language::De => value.replace('.', ","),
            Language::En => value,
        }
    };
    let total = say("Total", "Summe");
    for (name, pointer) in [
        (say("Material", "Material"), "/figures/material/amount"),
        (
            format!(
                "{} {} %",
                say("Material markup", "Materialaufschlag"),
                percent("/settings/material_markup_percent")
            ),
            "/figures/markup/amount",
        ),
        (
            format!(
                "{} {} {}",
                say("Labour", "Arbeit"),
                percent("/figures/hours"),
                say("h", "Std.")
            ),
            "/figures/labour/amount",
        ),
        (
            say("Travel and other", "Reise und Sonstiges"),
            "/figures/other/amount",
        ),
        (
            format!(
                "{} {} %",
                say("Reserve", "Reserve"),
                percent("/settings/reserve_percent")
            ),
            "/figures/reserve/amount",
        ),
        (
            say("Before rounding", "Vor Rundung"),
            "/figures/before_rounding/amount",
        ),
        (say("Offer, net", "Angebot netto"), "/figures/price/amount"),
        (say("Margin", "Marge"), "/figures/margin/amount"),
    ] {
        rows.push(sum(
            &total,
            total.clone(),
            name,
            Cell::Empty,
            money(saved, pointer),
        ));
    }
    rows.push(sum(
        &total,
        total.clone(),
        say("Cost", "Kosten"),
        money(saved, "/figures/cost/amount"),
        Cell::Empty,
    ));
    Some(Table {
        name: format!(
            "{} {} v{}",
            say("Calculation internal", "Kalkulation intern"),
            text(saved, "/quotation_number"),
            text(saved, "/version")
        )
        .replace("  ", " "),
        notes: vec![say(
            "INTERNAL - not for the customer",
            "INTERN - nicht an den Kunden geben",
        )],
        header: [
            ("Package", "Paket"),
            ("Kind", "Art"),
            ("Name", "Bezeichnung"),
            ("Article no.", "Artikelnummer"),
            ("Revision", "Revision"),
            ("Quantity", "Menge"),
            ("Unit", "Einheit"),
            ("Cost rate", "Kostensatz"),
            ("Cost", "Kosten"),
            ("Charge rate", "Verrechnungssatz"),
            ("Amount (EUR)", "Betrag (EUR)"),
            ("Note", "Notiz"),
        ]
        .map(|(en, de)| say(en, de))
        .to_vec(),
        rows,
    })
}
