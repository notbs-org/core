//! The assistant's typed read tools, shared by the owners that publish them and the Registry
//! that offers them to the model.
//!
//! Each owning service answers `GET /v1/assistant/tools` with its [`Catalog`]: per tool a name,
//! a description in business words, typed parameters, the result columns and the permission it
//! needs. `POST /v1/assistant/tools/{name}` runs one tool with a JSON object of arguments and
//! the caller's own credentials and returns a [`Table`]. A new question then needs one new
//! query in the owning service; Registry discovers it without changes.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

/// Where an owner publishes its catalog.
pub const CATALOG_PATH: &str = "/v1/assistant/tools";

/// Where an owner runs one of its tools.
pub fn tool_path(name: &str) -> String {
    format!("{CATALOG_PATH}/{name}")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub tools: Vec<Spec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    /// Lowercase letters, digits and `_`; unique across all owners.
    pub name: String,
    /// What the tool answers, in business words, for the model and for people.
    pub description: String,
    /// The owner permission the caller needs; the owner checks it again on every call.
    pub permission: String,
    /// The record kind of each row, for example `article`.
    pub kind: String,
    pub parameters: Vec<Param>,
    pub columns: Vec<Column>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    /// Text of 1 to `maximum` (default 100) characters.
    Text,
    /// A whole number from 1 to `maximum` (default 1000).
    Integer,
    /// A counted number of pieces, 0 to `maximum` (default 1000000).
    Count,
    Boolean,
    /// One record ID.
    Id,
    /// 1 to `maximum` (default 100) distinct texts of up to 100 characters, for example the
    /// SKUs of an earlier result.
    Texts,
    /// One of `choices`.
    Choice,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Param {
    pub name: String,
    pub description: String,
    #[serde(rename = "type")]
    pub kind: ParamType,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximum: Option<u32>,
}

impl Param {
    pub fn new(name: &str, kind: ParamType, description: &str) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            kind,
            required: false,
            choices: Vec::new(),
            maximum: None,
        }
    }

    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    pub fn choices(mut self, choices: &[&str]) -> Self {
        self.choices = choices.iter().map(|choice| (*choice).into()).collect();
        self
    }

    pub fn maximum(mut self, maximum: u32) -> Self {
        self.maximum = Some(maximum);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnType {
    Text,
    /// A whole number.
    Number,
    /// `{"amount": "12.50", "currency": "EUR"}`, an exact decimal; a unit price adds the
    /// quantity it is for: `"per": {"value": "1", "unit": "EA"}`.
    Money,
    /// `{"value": "3", "unit": "EA"}`, an exact decimal.
    Quantity,
    /// `YYYY-MM-DD`.
    Date,
    /// A record ID.
    Id,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Column {
    pub key: String,
    /// An English label; Registry gives it in German for a German request (see [`present`]).
    pub label: String,
    #[serde(rename = "type")]
    pub kind: ColumnType,
}

impl Column {
    pub fn new(key: &str, label: &str, kind: ColumnType) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            kind,
        }
    }
}

/// The most rows of one result.
pub const MAX_ROWS: usize = 100;

/// A typed result: `rows` hold the `columns` by key (a missing key is an empty cell), and
/// `total` counts every match even when fewer rows are returned. `query` is what produced it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    pub kind: String,
    pub columns: Vec<Column>,
    pub rows: Vec<Map<String, Value>>,
    pub total: u64,
    /// What every match adds up to, also when fewer rows are returned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sums: Vec<Sum>,
    /// What is true of every match, in English: counts by kind, or what was not checked. The
    /// model sees only the first rows, so what must not get lost stands here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub query: Query,
}

/// The sum of a money column over every match.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sum {
    /// The key of the column.
    pub key: String,
    pub label: String,
    /// `{"amount": "12.50", "currency": "EUR"}`.
    pub sum: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    /// The owning service, filled in by Registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub tool: String,
    pub arguments: Map<String, Value>,
}

impl Table {
    /// More `rows` than [`MAX_ROWS`] are cut; `total` says how many there are.
    pub fn new(
        spec: &Spec,
        arguments: Map<String, Value>,
        mut rows: Vec<Map<String, Value>>,
        total: u64,
    ) -> Self {
        rows.truncate(MAX_ROWS);
        Self {
            kind: spec.kind.clone(),
            columns: spec.columns.clone(),
            rows,
            total,
            sums: Vec::new(),
            note: None,
            query: Query {
                service: None,
                tool: spec.name.clone(),
                arguments,
            },
        }
    }

    /// The table as a person sees it: column labels in German when `german` (a label without a
    /// translation stays English), and without the ID columns a business number column already
    /// names (see [`present`]). Rows keep every cell, so the IDs still link the records.
    pub fn present(&mut self, german: bool) {
        present(&mut self.columns, german);
        // The Workspace names the states of these two itself.
        if matches!(self.kind.as_str(), "open_item" | "invoice_export") {
            return;
        }
        for row in &mut self.rows {
            for key in WORDED {
                let Some(word) = row.get(*key).and_then(Value::as_str) else {
                    continue;
                };
                let said = match worded(word) {
                    Some((_, said)) if german => said,
                    Some((said, _)) => said,
                    None => continue,
                };
                row.insert((*key).into(), said.into());
            }
        }
    }

    /// The distinct texts of one column, in row order, for example the SKUs to ask about next.
    pub fn texts(&self, key: &str) -> Vec<String> {
        let mut texts: Vec<String> = Vec::new();
        for text in self.rows.iter().filter_map(|row| row.get(key)?.as_str()) {
            if !texts.iter().any(|known| known == text) {
                texts.push(text.to_owned());
            }
        }
        texts
    }
}

/// The columns whose cells are words of a fixed list, not names or texts of the company.
const WORDED: &[&str] = &[
    "age_basis",
    "date_basis",
    "finding",
    "kind",
    "relation",
    "severity",
    "shipping",
    "state",
    "status",
];

/// A word the tools use in a cell, for a person: in English and German.
fn worded(word: &str) -> Option<(&'static str, &'static str)> {
    Some(match word {
        "open" => ("open", "offen"),
        "in work" => ("in work", "in Arbeit"),
        "done" => ("done", "erledigt"),
        "draft" => ("draft", "Entwurf"),
        "issued" => ("issued", "ausgestellt"),
        "confirmed" => ("confirmed", "bestätigt"),
        "expected" => ("expected", "erwartet"),
        "cancelled" => ("cancelled", "storniert"),
        "partly_paid" => ("partly paid", "teilweise bezahlt"),
        "paid" => ("paid", "bezahlt"),
        "overdue" => ("overdue", "überfällig"),
        "matched" => ("matches the order", "passt zur Bestellung"),
        "exception" => ("differs from the order", "weicht ab"),
        "disputed" => ("disputed", "beanstandet"),
        "not_shipped" => ("not shipped", "nicht geliefert"),
        "partly_shipped" => ("partly shipped", "teilweise geliefert"),
        "shipped" => ("shipped", "geliefert"),
        "at_least" => ("at least", "mindestens"),
        "receipts" => ("from receipts", "aus Wareneingängen"),
        "goods" => ("goods", "Ware"),
        "machine" => ("machine", "Maschine"),
        "spare_part" => ("spare part", "Ersatzteil"),
        "bought_in_part" => ("bought-in part", "Kaufteil"),
        "service" => ("service", "Dienstleistung"),
        "active" => ("active", "aktiv"),
        "disabled" => ("disabled", "gesperrt"),
        "direct" => ("direct", "direkt"),
        "indirect" => ("indirect", "indirekt"),
        "error" => ("error", "Fehler"),
        "warning" => ("warning", "Warnung"),
        "info" => ("note", "Hinweis"),
        "no_price" => ("no purchase price", "kein Einkaufspreis"),
        "no_supplier" => ("no preferred supplier", "kein Hauptlieferant"),
        "quantity_deviation" => ("unusual quantity", "Menge ungewöhnlich"),
        "replaced_part" => ("replaced part", "Teil ist ersetzt"),
        "missing_part" => ("part may be missing", "Teil fehlt vielleicht"),
        "extra_part" => ("part may be too much", "Teil vielleicht zu viel"),
        "No capacity set" => ("No capacity set", "keine Kapazität hinterlegt"),
        "draft, not issued, not valid" => (
            "draft, not issued, not valid",
            "Entwurf, nicht ausgestellt, nicht gültig",
        ),
        "issued, valid now" => ("issued, valid now", "ausgestellt, jetzt gültig"),
        "accepted by the customer" => ("accepted by the customer", "vom Kunden angenommen"),
        "declined by the customer" => ("declined by the customer", "vom Kunden abgelehnt"),
        "expired, no longer valid" => ("expired, no longer valid", "abgelaufen, nicht mehr gültig"),
        "replaced by a later version, not valid" => (
            "replaced by a later version, not valid",
            "durch eine neuere Version ersetzt, nicht gültig",
        ),
        _ => return None,
    })
}

/// Columns for a person: labels in German when `german`, and no `{record}_id` column when the
/// same record's number or code column is there (`{record}_number`, `{record}_code`, or `sku`
/// for `article_id`, the serial number for `instance_id`). An ID without such a column stays, as the only reference to its record.
pub fn present(columns: &mut Vec<Column>, german: bool) {
    let keys: Vec<String> = columns.iter().map(|column| column.key.clone()).collect();
    let named = |record: &str| {
        keys.iter().any(|key| {
            // A recurring invoice shows its title, and only its ID opens it.
            (*key == record && record != "recurring_invoice")
                || *key == format!("{record}_number")
                || *key == format!("{record}_code")
                || (record == "article" && key == "sku")
                || (record == "instance" && key == "serial_number")
                || (record == "version" && (key == "version" || key == "sku"))
        })
    };
    columns.retain(|column| {
        column.kind != ColumnType::Id || !column.key.strip_suffix("_id").is_some_and(&named)
    });
    if german {
        for column in columns {
            if let Some(label) = self::german(&column.label) {
                column.label = label.into();
            }
        }
    }
}

/// The German label of an English column label the tools use.
pub fn german(label: &str) -> Option<&'static str> {
    Some(match label {
        "At delivery" => "Bei Auslieferung",
        "Details" => "Angaben",
        "Quantity × price difference" => "Menge × Preisdifferenz",
        "Issued in 12 months" => "Abgang in 12 Monaten",
        "Severity" => "Dringlichkeit",
        "Finding" => "Befund",
        "Differs from the order" => "Abweichung zur Bestellung",
        "Net difference" => "Differenz netto",
        "Reason given" => "Begründung",
        "State" => "Stand",
        "Total as on its paper" => "Gesamt laut Beleg",
        "Reference quantity" => "Vergleichsmenge",
        "Change in percent" => "Änderung in Prozent",
        "Reference" => "Vergleich",
        "Suggestion" => "Vorschlag",
        "Tags" => "Tags",
        "Attributes" => "Merkmale",
        "Fact" => "Angabe",
        "What" => "Was",
        "Year" => "Jahr",
        "Count" => "Anzahl",
        "Of" => "Von insgesamt",
        "Percent" => "Prozent",
        "Outstanding" => "Offen",
        "Overdue" => "Überfällig",
        "Number" => "Nummer",
        "Key" => "Schlüssel",
        "Subject" => "Betreff",
        "After" => "Nachher",
        "Age basis" => "Altersbasis",
        "Amount" => "Betrag",
        "Article" => "Artikel",
        "Article ID" => "Artikel-ID",
        "Available" => "Verfügbar",
        "Awaiting supplier confirmation" => "Warten auf Lieferantenbestätigung",
        "Balance" => "Offener Betrag",
        "Before" => "Vorher",
        "Bin" => "Lagerplatz",
        "Booking batch" => "Buchungsstapel",
        "Capacity" => "Kapazität",
        "Change" => "Änderung",
        "Content" => "Inhalt",
        "Cash discount %" => "Skonto %",
        "Cash discount until" => "Skonto bis",
        "Cost" => "Kosten",
        "Counted" => "Gezählt",
        "Expected" => "Erwartet",
        "Loses reserved" => "Verliert reserviert",
        "Customer" => "Kunde",
        "Customer code" => "Kundennummer",
        "Customer ID" => "Kunden-ID",
        "Date basis" => "Datumsbasis",
        "Delivery note" => "Lieferschein",
        "Days in stock" => "Tage im Lager",
        "Days overdue" => "Tage überfällig",
        "Days without issue" => "Tage ohne Abgang",
        "Delivery date" => "Liefertermin",
        "Documents (ZIP)" => "Belege (ZIP)",
        "Due" => "Fällig",
        "Changed on" => "Geändert am",
        "Done on" => "Erledigt am",
        "Due date" => "Fälligkeit",
        "Export ID" => "Export-ID",
        "Exported at" => "Exportiert am",
        "File" => "Datei",
        "Format" => "Format",
        "From" => "Von",
        "Hours" => "Stunden",
        "In stock since" => "Im Lager seit",
        "Inside" => "Verbaut in",
        "Installed unit" => "Verbaute Einheit",
        "Instance ID" => "Einheit-ID",
        "Invoice" => "Rechnung",
        "Invoice date" => "Rechnungsdatum",
        "Invoice ID" => "Rechnungs-ID",
        "Invoice total" => "Rechnungsbetrag",
        "Invoices" => "Rechnungen",
        "Item" => "Posten",
        "Kind" => "Art",
        "Last issue" => "Letzter Abgang",
        "Last sign-in" => "Letzte Anmeldung",
        "Looked after by" => "Zuständig",
        "Lead time (days)" => "Lieferzeit (Tage)",
        "Margin" => "Marge",
        "Material" => "Material",
        "Month" => "Monat",
        "Monthly limit" => "Monatslimit",
        "Name" => "Name",
        "Net revenue" => "Nettoumsatz",
        "Net total" => "Nettosumme",
        "On hand" => "Bestand",
        "Next step" => "Nächster Schritt",
        "Open amount" => "Offener Betrag",
        "Open service cases" => "Offene Servicefälle",
        "Open" => "Offen",
        "Order" => "Auftrag",
        "Ordered" => "Bestellt",
        "Ready for pickup" => "Abholbereit",
        "Shipped" => "Versandt",
        "Order ID" => "Auftrags-ID",
        "Order value" => "Auftragswert",
        "Orders" => "Aufträge",
        "Overdue purchase orders" => "Überfällige Bestellungen",
        "Package" => "Paket",
        "Paid on" => "Bezahlt am",
        "Partner" => "Geschäftspartner",
        "Payment" => "Zahlung",
        "Payment reference" => "Verwendungszweck",
        "Price" => "Preis",
        "Problem" => "Problem",
        "Product" => "Produkt",
        "Purchase order" => "Bestellung",
        "Purchase order ID" => "Bestell-ID",
        "Purchase price" => "Einkaufspreis",
        "Purchase price at quantity" => "Einkaufspreis bei Menge",
        "Purchase quantity breaks" => "Einkaufsstaffeln",
        "Quantity" => "Menge",
        "Quantity after" => "Menge nachher",
        "Quantity before" => "Menge vorher",
        "Quantity per piece" => "Menge pro Stück",
        "Quotation" => "Angebot",
        "Quotation ID" => "Angebots-ID",
        "Reason" => "Grund",
        "Recorded since" => "Erfasst seit",
        "Relation" => "Beziehung",
        "Reported by" => "Gemeldet von",
        "Reserved" => "Reserviert",
        "Revision" => "Revision",
        "Roles" => "Rollen",
        "Sales order ID" => "Auftrags-ID",
        "Sales price" => "Verkaufspreis",
        "Sales price VAT" => "Verkaufspreis USt.",
        "Sales price at quantity" => "Verkaufspreis bei Menge",
        "Sales quantity breaks" => "Verkaufsstaffeln",
        "Serial number" => "Seriennummer",
        "Service case" => "Servicefall",
        "Shipped at" => "Geliefert am",
        "Shipping status" => "Lieferstatus",
        "SKU" => "Artikelnummer",
        "Spent" => "Ausgegeben",
        "Start export" => "Export starten",
        "Rows" => "Zeilen",
        "Status" => "Status",
        "Still to come" => "Noch offen",
        "Supplier" => "Lieferant",
        "Supplier article number" => "Lieferantenartikelnummer",
        "To" => "Bis",
        "Used" => "Belegt",
        "User name" => "Benutzername",
        "Valid until" => "Gültig bis",
        "Version" => "Version",
        "Version ID" => "Versions-ID",
        "Warehouse" => "Lager",
        "Work done" => "Ausgeführte Arbeit",
        _ => return None,
    })
}

/// A canonical, non-nil, lowercase hyphenated UUID.
pub fn canonical(text: &str) -> Option<Uuid> {
    Uuid::try_parse(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
}

pub fn valid_name(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

impl Spec {
    /// A catalog entry Registry can offer: well-formed names and bounded texts.
    pub fn valid(&self) -> bool {
        let text = |value: &str, max: usize| {
            !value.trim().is_empty()
                && value.chars().count() <= max
                && !value.chars().any(char::is_control)
        };
        valid_name(&self.name)
            && text(&self.description, 400)
            && text(&self.permission, 100)
            && valid_name(&self.kind)
            && self.parameters.len() <= 12
            && self.parameters.iter().all(|param| {
                valid_name(&param.name)
                    && text(&param.description, 200)
                    && (param.kind == ParamType::Choice) == !param.choices.is_empty()
                    && param.choices.len() <= 20
                    && param.choices.iter().all(|choice| valid_name(choice))
            })
            && (1..=20).contains(&self.columns.len())
            && self
                .columns
                .iter()
                .all(|column| valid_name(&column.key) && text(&column.label, 60))
    }

    /// Checks arguments against the parameters: no unknown or missing ones, every value of its
    /// type and within its bounds. Returns them normalized.
    pub fn arguments(&self, value: &Value) -> Result<Map<String, Value>, &'static str> {
        let given = value.as_object().ok_or("Arguments must be an object")?;
        if given
            .keys()
            .any(|key| !self.parameters.iter().any(|param| &param.name == key))
        {
            return Err("Unknown argument");
        }
        let mut checked = Map::new();
        for param in &self.parameters {
            let Some(value) = given.get(&param.name).filter(|value| !value.is_null()) else {
                if param.required {
                    return Err("A required argument is missing");
                }
                continue;
            };
            let value = match (param.name.as_str(), param.check(value)?) {
                ("sku", Value::String(text)) => stored_sku(&text).into(),
                ("skus", Value::Array(list)) => {
                    let mut skus: Vec<String> = Vec::with_capacity(list.len());
                    for sku in list.iter().filter_map(Value::as_str).map(stored_sku) {
                        if !skus.contains(&sku) {
                            skus.push(sku);
                        }
                    }
                    skus.into()
                }
                (_, value) => value,
            };
            checked.insert(param.name.clone(), value);
        }
        Ok(checked)
    }
}

/// An article number the way Master Data stores it: capital letters, digits and single hyphens.
/// A data sheet says "XY.42", the article is XY-42.
pub fn stored_sku(text: &str) -> String {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_uppercase()
}

/// The JSON Schema of an object with these parameters, for clients that are not the assistant.
/// [`Spec::arguments`] stays the check.
pub fn input_schema(parameters: &[Param]) -> Map<String, Value> {
    let properties: Map<String, Value> = parameters
        .iter()
        .map(|param| (param.name.clone(), param.schema()))
        .collect();
    let required: Vec<&str> = parameters
        .iter()
        .filter(|param| param.required)
        .map(|param| param.name.as_str())
        .collect();
    let mut schema = Map::new();
    schema.insert("type".into(), "object".into());
    schema.insert("properties".into(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".into(), required.into());
    }
    schema.insert("additionalProperties".into(), false.into());
    schema
}

impl Spec {
    /// The JSON Schema of the tool's [`Table`]. Cells are described, not constrained: an owner's
    /// unusual cell must not make a strict client drop the whole answer.
    pub fn output_schema(&self) -> Map<String, Value> {
        let cells: Map<String, Value> = self
            .columns
            .iter()
            .map(|column| {
                let format = match column.kind {
                    ColumnType::Text => "",
                    ColumnType::Number => ", a whole number",
                    ColumnType::Money => ", {amount, currency} as an exact decimal",
                    ColumnType::Quantity => ", {value, unit} as an exact decimal",
                    ColumnType::Date => ", YYYY-MM-DD",
                    ColumnType::Id => ", a record ID",
                };
                let text = format!("{}{format}", column.label);
                (column.key.clone(), serde_json::json!({"description": text}))
            })
            .collect();
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string", "description": "The record kind of each row"},
                "columns": {"type": "array"},
                "rows": {"type": "array", "items": {"type": "object", "properties": cells}},
                "total": {
                    "type": "integer",
                    "description": "Every match, also when fewer rows are returned"
                },
                "query": {"type": "object", "description": "What produced the table"},
            },
            "required": ["kind", "columns", "rows", "total", "query"],
        });
        match schema {
            Value::Object(schema) => schema,
            _ => Map::new(),
        }
    }
}

const MOST_COUNTED: u32 = 1_000_000;

impl Param {
    fn schema(&self) -> Value {
        let mut schema = match self.kind {
            ParamType::Text => serde_json::json!({
                "type": "string", "minLength": 1, "maxLength": self.maximum.unwrap_or(100)
            }),
            ParamType::Integer => serde_json::json!({
                "type": "integer", "minimum": 1, "maximum": self.maximum.unwrap_or(1000)
            }),
            ParamType::Count => serde_json::json!({
                "type": "integer", "minimum": 0, "maximum": self.maximum.unwrap_or(MOST_COUNTED)
            }),
            ParamType::Boolean => serde_json::json!({"type": "boolean"}),
            ParamType::Id => serde_json::json!({"type": "string", "format": "uuid"}),
            ParamType::Texts => serde_json::json!({
                "type": "array", "minItems": 1, "maxItems": self.maximum.unwrap_or(100),
                "items": {"type": "string", "minLength": 1, "maxLength": 100}
            }),
            ParamType::Choice => serde_json::json!({"type": "string", "enum": self.choices}),
        };
        schema["description"] = self.description.clone().into();
        schema
    }

    /// Validate one supplied argument, so a caller can identify which field needs correction.
    pub fn check(&self, value: &Value) -> Result<Value, &'static str> {
        let invalid = "An argument has the wrong type or is out of bounds";
        let maximum = |default: u32| u64::from(self.maximum.unwrap_or(default));
        match self.kind {
            ParamType::Text => {
                let text = value.as_str().map(str::trim).ok_or(invalid)?;
                let count = text.chars().count() as u64;
                (count >= 1 && count <= maximum(100) && !text.chars().any(char::is_control))
                    .then(|| Value::from(text))
                    .ok_or(invalid)
            }
            ParamType::Integer => value
                .as_u64()
                .filter(|number| (1..=maximum(1000)).contains(number))
                .map(Value::from)
                .ok_or(invalid),
            ParamType::Count => value
                .as_u64()
                .filter(|number| *number <= maximum(MOST_COUNTED))
                .map(Value::from)
                .ok_or(invalid),
            ParamType::Boolean => value.as_bool().map(Value::from).ok_or(invalid),
            ParamType::Id => value
                .as_str()
                .and_then(canonical)
                .map(|id| Value::from(id.to_string()))
                .ok_or(invalid),
            ParamType::Texts => {
                let list = value.as_array().ok_or(invalid)?;
                if list.is_empty() || list.len() as u64 > maximum(100) {
                    return Err(invalid);
                }
                let mut texts: Vec<&str> = Vec::with_capacity(list.len());
                for item in list {
                    let text = item.as_str().map(str::trim).ok_or(invalid)?;
                    if text.is_empty()
                        || text.chars().count() > 100
                        || text.chars().any(char::is_control)
                    {
                        return Err(invalid);
                    }
                    if !texts.contains(&text) {
                        texts.push(text);
                    }
                }
                Ok(Value::from(texts))
            }
            ParamType::Choice => value
                .as_str()
                .filter(|choice| self.choices.iter().any(|known| known == choice))
                .map(Value::from)
                .ok_or(invalid),
        }
    }
}

/// A money cell from an exact amount text and a currency code.
pub fn money(amount: &str, currency: &str) -> Value {
    serde_json::json!({"amount": amount, "currency": currency})
}

/// A quantity cell from an exact value text and a unit code.
pub fn quantity(value: &str, unit: &str) -> Value {
    serde_json::json!({"value": value, "unit": unit})
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec() -> Spec {
        Spec {
            name: "article_search".into(),
            description: "Articles by text, class and status, sorted by price.".into(),
            permission: "master-data.article.read".into(),
            kind: "article".into(),
            parameters: vec![
                Param::new("text", ParamType::Text, "Words of the SKU or name"),
                Param::new("skus", ParamType::Texts, "Only these articles"),
                Param::new("sort", ParamType::Choice, "Order").choices(&["price", "sku"]),
                Param::new("limit", ParamType::Integer, "Rows").maximum(50),
                Param::new("sku", ParamType::Text, "Exact SKU").required(),
            ],
            columns: vec![Column::new("sku", "SKU", ColumnType::Text)],
        }
    }

    #[test]
    fn arguments_are_checked_and_normalized() {
        let spec = spec();
        assert!(spec.valid());
        let checked = spec
            .arguments(
                &json!({"sku": " NM-1 ", "skus": ["NM-2", " NM-2"], "sort": "price", "limit": 5}),
            )
            .expect("valid");
        assert_eq!(
            Value::Object(checked),
            json!({"sku": "NM-1", "skus": ["NM-2"], "sort": "price", "limit": 5})
        );
        // As a data sheet writes them: the articles are stored with hyphens.
        let typed = spec
            .arguments(&json!({"sku": "xy.42", "skus": ["XY.42", "XY-42", "AB 7/3"]}))
            .expect("valid");
        assert_eq!(
            Value::Object(typed),
            json!({"sku": "XY-42", "skus": ["XY-42", "AB-7-3"]})
        );
        for bad in [
            json!({"text": "x"}),
            json!({"sku": "x", "other": 1}),
            json!({"sku": "x", "sort": "cheapest"}),
            json!({"sku": "x", "limit": 51}),
            json!({"sku": "x", "limit": 0}),
            json!({"sku": "x", "skus": []}),
            json!({"sku": "x", "skus": [""]}),
            json!({"sku": "x", "skus": [1]}),
            json!({"sku": "x", "id": "00000000-0000-0000-0000-000000000000"}),
            json!({"sku": ""}),
            json!(["sku"]),
        ] {
            assert!(spec.arguments(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_schemas_say_what_the_checks_enforce() {
        let spec = spec();
        let input = Value::Object(input_schema(&spec.parameters));
        assert_eq!(input["required"], json!(["sku"]));
        assert_eq!(input["additionalProperties"], json!(false));
        let properties = &input["properties"];
        assert_eq!(properties["limit"]["maximum"], 50);
        assert_eq!(properties["sort"]["enum"], json!(["price", "sku"]));
        assert_eq!(properties["skus"]["items"]["type"], "string");
        assert_eq!(
            properties["text"]["description"],
            "Words of the SKU or name"
        );
        let output = Value::Object(spec.output_schema());
        assert_eq!(
            output["properties"]["rows"]["items"]["properties"]["sku"]["description"],
            "SKU"
        );
        assert_eq!(input_schema(&[]).get("required"), None);
    }

    #[test]
    fn a_table_carries_its_query_and_column_texts() {
        let spec = spec();
        let rows = ["NM-1", "NM-2", "NM-1"]
            .map(|sku| json!({"sku": sku}).as_object().cloned().unwrap())
            .to_vec();
        let table = Table::new(&spec, Map::new(), rows, 7);
        assert_eq!(table.texts("sku"), ["NM-1", "NM-2"]);
        let text = serde_json::to_value(&table).unwrap();
        assert_eq!(
            text["query"],
            json!({"tool": "article_search", "arguments": {}})
        );
        assert_eq!(text["total"], 7);
        assert_eq!(
            text["columns"][0],
            json!({"key": "sku", "label": "SKU", "type": "text"})
        );
    }

    #[test]
    fn a_presented_table_says_its_states_in_words() {
        let mut spec = spec();
        spec.columns = vec![
            Column::new("name", "Name", ColumnType::Text),
            Column::new("status", "Status", ColumnType::Text),
        ];
        let rows = vec![
            json!({"name": "open", "status": "partly_paid"})
                .as_object()
                .cloned()
                .unwrap(),
        ];
        let mut table = Table::new(&spec, Map::new(), rows, 1);
        let mut english = table.clone();
        table.present(true);
        assert_eq!(table.rows[0]["status"], "teilweise bezahlt");
        assert_eq!(table.rows[0]["name"], "open");
        english.present(false);
        assert_eq!(english.rows[0]["status"], "partly paid");
    }

    #[test]
    fn a_presented_table_drops_ids_a_number_names_and_speaks_german() {
        let mut columns = vec![
            Column::new("invoice_number", "Invoice", ColumnType::Text),
            Column::new("customer", "Customer", ColumnType::Text),
            Column::new("invoice_id", "Invoice ID", ColumnType::Id),
            Column::new("article_id", "Article ID", ColumnType::Id),
            Column::new("export_id", "Export ID", ColumnType::Id),
        ];
        present(&mut columns, true);
        let shown: Vec<(&str, &str)> = columns
            .iter()
            .map(|column| (column.key.as_str(), column.label.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("invoice_number", "Rechnung"),
                ("customer", "Kunde"),
                ("article_id", "Artikel-ID"),
                ("export_id", "Export-ID"),
            ]
        );
        let mut columns = vec![
            Column::new("sku", "SKU", ColumnType::Text),
            Column::new("article_id", "Article ID", ColumnType::Id),
        ];
        present(&mut columns, false);
        assert_eq!(columns, [Column::new("sku", "SKU", ColumnType::Text)]);
    }

    #[test]
    fn a_recurring_invoice_keeps_the_id_that_opens_it() {
        let mut columns = vec![
            Column::new("recurring_invoice", "Recurring invoice", ColumnType::Text),
            Column::new("recurring_invoice_id", "ID", ColumnType::Id),
        ];
        present(&mut columns, true);
        assert_eq!(columns.len(), 2);
    }
}
