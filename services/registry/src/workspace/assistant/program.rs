//! The commands a model may prepare, the assistant's own and, for some of them, a person's own AI
//! program over MCP, with arguments it can name in plain words. Preparing stores a proposal and writes nothing; the person
//! confirms it in the Workspace. Users, roles, imports and the company's letterhead stay out.
use super::{
    Answer, Kind,
    actions::{self, Command, Item, Party, Wanted},
    company,
    process::{Language, Run},
    register::Role,
    tagging,
    tools::InvalidArguments,
};
use crate::workspace::{intent::Catalog, owner::Owners};
use axum::http::{HeaderValue, StatusCode};
use nabs_identity::Scope;
use nabs_mcp::{Effect, Refusal, Tool as Description};
use serde_json::{Map, Value, json};

/// One command a program may prepare for this person.
pub(in crate::workspace) struct Proposable(Kind);

const KINDS: [Kind; 12] = [
    Kind::SalesQuotation,
    Kind::SalesOrderFromQuotation,
    Kind::PurchaseOrderDrafts,
    Kind::StockPurchaseOrder,
    Kind::GoodsReceipt,
    Kind::Shipment,
    Kind::QuotationMail,
    Kind::InvoiceMail,
    Kind::PurchaseOrderMail,
    Kind::ServiceCase,
    Kind::ArticleRegistration,
    Kind::PartnerRegistration,
];

/// Only for the assistant: the person sees the conversation the command came from.
const ASSISTANT_ONLY: [Kind; 9] = [
    Kind::OrderDeliveryDate,
    Kind::OrderRemainderCancellation,
    Kind::ReorderPurchaseOrders,
    Kind::AssemblyOrder,
    Kind::AssemblyCompletion,
    Kind::StockCorrection,
    Kind::WorkingTime,
    Kind::RecordTagging,
    Kind::CompanyProfile,
];

/// Everything the assistant's model may prepare for this person.
pub(super) fn for_the_assistant(granted: &[Catalog], owners: &Owners) -> Vec<Proposable> {
    let mut commands = proposable(granted, owners);
    commands.extend(
        ASSISTANT_ONLY
            .into_iter()
            .filter(|kind| granted.contains(&kind.catalog()) && kind.served(owners))
            .map(Proposable),
    );
    commands
}

/// The commands whose rights the person holds and whose services run here.
pub(in crate::workspace) fn proposable(granted: &[Catalog], owners: &Owners) -> Vec<Proposable> {
    KINDS
        .into_iter()
        .filter(|kind| granted.contains(&kind.catalog()) && kind.served(owners))
        .map(Proposable)
        .collect()
}

fn text(description: &str, most: usize) -> Value {
    json!({"type": "string", "minLength": 1, "maxLength": most, "description": description})
}

fn lines() -> Value {
    json!({
        "type": "array", "minItems": 1, "maxItems": actions::MAX_LINES,
        "items": {
            "type": "object",
            "properties": {
                "article": text("The article's SKU, or its exact name", 120),
                "quantity": {"type": "integer", "minimum": 1, "maximum": actions::MAX_QUANTITY},
            },
            "required": ["article", "quantity"],
            "additionalProperties": false,
        },
    })
}

impl Proposable {
    /// Name, purpose, properties and the required ones.
    fn shape(&self) -> (&'static str, &'static str, Value, &'static [&'static str]) {
        match self.0 {
            Kind::SalesQuotation => (
                "propose_quotation",
                "A draft quotation at today's sales prices.",
                json!({"customer": text("The customer's code or exact name", 120), "lines": lines()}),
                &["customer", "lines"],
            ),
            Kind::StockPurchaseOrder => (
                "propose_stock_purchase",
                "A draft purchase order for stock from one supplier.",
                json!({"supplier": text("The supplier's code or exact name", 120), "lines": lines()}),
                &["supplier", "lines"],
            ),
            Kind::SalesOrderFromQuotation => (
                "propose_order_from_quotation",
                "The Sales order from an accepted quotation.",
                json!({"quotation_number": text("The number as the person or a result gives it", 24)}),
                &["quotation_number"],
            ),
            Kind::PurchaseOrderDrafts => (
                "propose_purchase_orders",
                "Draft purchase orders for the parts a confirmed Sales order still misses.",
                json!({"order_number": text("The number as the person or a result gives it", 24)}),
                &["order_number"],
            ),
            Kind::GoodsReceipt => (
                "propose_goods_receipt",
                "Book the receipt of everything still open on an issued purchase order.",
                json!({"purchase_order_number": text("The number as the person or a result gives it", 24)}),
                &["purchase_order_number"],
            ),
            Kind::Shipment => (
                "propose_shipment",
                "Ship what is reserved and ready for a confirmed Sales order.",
                json!({"order_number": text("The number as the person or a result gives it", 24)}),
                &["order_number"],
            ),
            Kind::QuotationMail => (
                "propose_quotation_mail",
                "Send an issued quotation with its PDF to the customer's contact address.",
                json!({"quotation_number": text("The number as the person or a result gives it", 24)}),
                &["quotation_number"],
            ),
            Kind::InvoiceMail => (
                "propose_invoice_mail",
                "Send an issued invoice with its PDF to the customer's contact address.",
                json!({"invoice_number": text("The number as the person or a result gives it", 24)}),
                &["invoice_number"],
            ),
            Kind::PurchaseOrderMail => (
                "propose_purchase_order_mail",
                "Send an issued purchase order with its PDF to the supplier's contact address.",
                json!({"purchase_order_number": text("The number as the person or a result gives it", 24)}),
                &["purchase_order_number"],
            ),
            Kind::ServiceCase => (
                "propose_service_case",
                "A service case for a delivered product. Name the customer, the product or both.",
                json!({
                    "customer": text("The customer's code or name", 120),
                    "product": text("Serial number, article number or name of the product", 120),
                    "problem": text("What is wrong, in the customer's words", 2000),
                    "contact": text("Who reported it", 120),
                    "assignee": text("The colleague who takes care of it", 120),
                    "due_on": {"type": "string", "format": "date"},
                }),
                &["problem"],
            ),
            Kind::ArticleRegistration => (
                "propose_article",
                "A new article as a draft. Search first whether it already exists.",
                json!({"sku": text("The new article number", 32), "name": text("Its name", 120)}),
                &["sku", "name"],
            ),
            Kind::OrderDeliveryDate => (
                "propose_order_delivery_date",
                "Set a confirmed Sales order's delivery date to the first day everything can be there.",
                json!({"order_number": text("The number as the person or a result gives it", 24)}),
                &["order_number"],
            ),
            Kind::OrderRemainderCancellation => (
                "propose_cancel_open_rest",
                "Cancel what is not yet delivered on a confirmed Sales order.",
                json!({
                    "order_number": text("The number as the person or a result gives it", 24),
                    "reason": text("Why, in the person's words", 120),
                }),
                &["order_number", "reason"],
            ),
            Kind::ReorderPurchaseOrders => (
                "propose_reorder",
                "Draft purchase orders for everything below its minimum stock.",
                json!({}),
                &[],
            ),
            Kind::AssemblyOrder => (
                "propose_assembly_order",
                "The assembly order for a confirmed Sales order.",
                json!({"order_number": text("The number as the person or a result gives it", 24)}),
                &["order_number"],
            ),
            Kind::AssemblyCompletion => (
                "propose_assembly_completion",
                "Report the finished pieces of an assembly order.",
                json!({"assembly_order_number": text("The number as the person or a result gives it", 24)}),
                &["assembly_order_number"],
            ),
            Kind::StockCorrection => (
                "propose_stock_correction",
                "Set the stock of an article to what was counted.",
                json!({
                    "article": text("The article's SKU, or its exact name", 120),
                    "counted": {"type": "integer", "minimum": 0, "maximum": actions::MAX_QUANTITY},
                    "reason": text("Why it differs, in the person's words", 120),
                }),
                &["article", "counted", "reason"],
            ),
            Kind::WorkingTime => (
                "propose_working_time",
                "The person's own working time. start: working on something from now on (minutes: \
                 already for so long); stop: a break or the end of the day; add: time already \
                 spent (minutes needed); correct or remove: the latest entry, or the one on record.",
                json!({
                    "action": {
                        "type": "string", "enum": ["start", "stop", "add", "correct", "remove"]
                    },
                    "record": text("Number of the order, assembly order or service case", 60),
                    "minutes": {"type": "integer", "minimum": 1, "maximum": 1440},
                    "day": {"type": "string", "format": "date"},
                }),
                &["action"],
            ),
            Kind::RecordTagging => (
                "propose_tag",
                "Put a tag on articles, customers or suppliers.",
                json!({
                    "on": {"type": "string", "enum": ["articles", "customers", "suppliers"]},
                    "codes": {
                        "type": "array", "minItems": 1, "maxItems": 20,
                        "items": text("SKU, customer or supplier code", 60),
                    },
                    "tag": text("The tag without #", 40),
                }),
                &["on", "codes", "tag"],
            ),
            Kind::CompanyProfile => (
                "propose_company_address",
                "Change the company's own address on documents.",
                json!({
                    "street": text("Street and number", 120),
                    "postal_code": text("Postal code", 20),
                    "city": text("City", 120),
                }),
                &["street", "postal_code", "city"],
            ),
            _ => (
                "propose_partner",
                "A new customer or supplier. Search first whether it already exists. Give the \
                 whole address when you know it: documents need it, and the contact is only kept \
                 together with it.",
                json!({
                    "role": {"type": "string", "enum": ["customer", "supplier"]},
                    "name": text("The company's name", 120),
                    "contact": text("A mail address or phone number", 120),
                    "street": text("Street and number", 120),
                    "postal_code": text("Postal code", 20),
                    "city": text("City", 120),
                    "country": text("Two letters, for example DE", 2),
                }),
                &["role", "name"],
            ),
        }
    }

    pub(in crate::workspace) fn describe(&self) -> Description {
        let (name, purpose, mut properties, required) = self.shape();
        properties["language"] = json!({
            "type": "string", "enum": ["de", "en"],
            "description": "The language the person speaks with you",
        });
        let mut needed = vec!["language"];
        needed.extend(required);
        let mut input = Map::new();
        input.insert("type".into(), json!("object"));
        input.insert("properties".into(), properties);
        input.insert("required".into(), json!(needed));
        input.insert("additionalProperties".into(), json!(false));
        Description {
            name: name.into(),
            purpose: format!(
                "Prepares: {purpose} Nothing is written until the person opens the returned \
                 link and confirms."
            ),
            input,
            output: None,
            permissions: self
                .0
                .catalog()
                .permissions()
                .iter()
                .map(|permission| (*permission).to_owned())
                .collect(),
            effect: Effect::Propose,
        }
    }

    /// Name, purpose and argument schema for the assistant's model, which speaks the person's
    /// language already.
    pub(super) fn offer(&self) -> (&'static str, &'static str, Value) {
        let (name, purpose, properties, required) = self.shape();
        let schema = json!({"type": "object", "properties": properties, "required": required});
        (name, purpose, schema)
    }

    pub(super) fn command(
        &self,
        arguments: &Map<String, Value>,
    ) -> Result<Command, InvalidArguments> {
        let (_, _, properties, required) = self.shape();
        if arguments.keys().any(|key| properties.get(key).is_none())
            || required.iter().any(|key| !arguments.contains_key(*key))
        {
            return Err(InvalidArguments);
        }
        let of = |key: &str| said(arguments.get(key));
        let command = match self.0 {
            Kind::SalesQuotation => Command::Quotation {
                customer: Party::Name(of("customer")?),
                lines: wanted(arguments.get("lines"))?,
            },
            Kind::StockPurchaseOrder => Command::StockPurchase {
                supplier: of("supplier")?,
                lines: wanted(arguments.get("lines"))?,
            },
            Kind::ArticleRegistration => Command::Article {
                sku: Some(of("sku")?),
                name: Some(of("name")?),
                attached: None,
            },
            Kind::PartnerRegistration => Command::Partner {
                role: match of("role")?.as_str() {
                    "customer" => Role::Customer,
                    "supplier" => Role::Supplier,
                    _ => return Err(InvalidArguments),
                },
                name: Some(of("name")?),
                contact: arguments
                    .contains_key("contact")
                    .then(|| of("contact"))
                    .transpose()?,
                address: address(arguments)?,
                attached: None,
            },
            Kind::OrderDeliveryDate => Command::DeliveryDate(number_of(arguments, "SO-")?),
            Kind::OrderRemainderCancellation => Command::Remainder {
                number: number_of(arguments, "SO-")?,
                reason: of("reason")?,
            },
            Kind::ReorderPurchaseOrders => Command::Reorder,
            Kind::AssemblyOrder => Command::Assembly(number_of(arguments, "SO-")?),
            Kind::AssemblyCompletion => Command::AssemblyCompletion(
                actions::assembly_number(&of("assembly_order_number")?).ok_or(InvalidArguments)?,
            ),
            Kind::StockCorrection => Command::StockCorrection {
                item: Item::Text(of("article")?),
                counted: arguments
                    .get("counted")
                    .and_then(Value::as_u64)
                    .and_then(|counted| u32::try_from(counted).ok())
                    .filter(|counted| *counted <= actions::MAX_QUANTITY)
                    .ok_or(InvalidArguments)?,
                reason: of("reason")?,
            },
            Kind::RecordTagging => Command::Tagging {
                role: match of("on")?.as_str() {
                    "articles" => None,
                    "customers" => Some(Role::Customer),
                    "suppliers" => Some(Role::Supplier),
                    _ => return Err(InvalidArguments),
                },
                subject: tagging::Subject::Codes(
                    arguments
                        .get("codes")
                        .and_then(Value::as_array)
                        .filter(|codes| (1..=20).contains(&codes.len()))
                        .ok_or(InvalidArguments)?
                        .iter()
                        .map(|code| said(Some(code)))
                        .collect::<Result<_, _>>()?,
                ),
                tag: tagging::nabs_tag(&of("tag")?).ok_or(InvalidArguments)?,
            },
            Kind::CompanyProfile => Command::CompanyAddress(
                company::Address::parse(&format!(
                    "{}, {} {}",
                    of("street")?,
                    of("postal_code")?,
                    of("city")?
                ))
                .ok_or(InvalidArguments)?,
            ),
            // Numbers and service cases have one check; none of them takes an ID.
            kind => actions::validate(kind, arguments)?,
        };
        Ok(command)
    }

    /// Read what the command needs with the person's own credentials. The answer holds the
    /// prepared command, or says why there is none.
    pub(in crate::workspace) async fn prepare(
        &self,
        owners: &Owners,
        granted: &[Catalog],
        denied: &[&'static str],
        mut arguments: Map<String, Value>,
        scope: Scope,
        bearer: &HeaderValue,
    ) -> Result<Answer, Refusal> {
        let language = match arguments
            .remove("language")
            .as_ref()
            .and_then(Value::as_str)
        {
            Some("de") => Language::German,
            Some("en") => Language::English,
            _ => return Err(Refusal::InvalidArguments),
        };
        let command = self
            .command(&arguments)
            .map_err(|_| Refusal::InvalidArguments)?;
        let mut run = Run::new(owners, granted, denied, scope, bearer, language);
        actions::prepare(command, &mut run)
            .await
            .map_err(|status| match status {
                StatusCode::FORBIDDEN => Refusal::Forbidden,
                _ => Refusal::Unavailable,
            })?;
        Ok(run.finish())
    }
}

/// The address of a new partner: whole or not at all.
fn address(arguments: &Map<String, Value>) -> Result<Option<Value>, InvalidArguments> {
    const PARTS: [&str; 4] = ["street", "postal_code", "city", "country"];
    if !PARTS.iter().any(|part| arguments.contains_key(*part)) {
        return Ok(None);
    }
    let mut address = Map::new();
    for part in PARTS {
        address.insert(part.into(), said(arguments.get(part))?.into());
    }
    let country = said(arguments.get("country"))?.to_ascii_uppercase();
    if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(InvalidArguments);
    }
    address.insert("country".into(), country.into());
    Ok(Some(address.into()))
}

fn said(value: Option<&Value>) -> Result<String, InvalidArguments> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| {
            (1..=120).contains(&text.chars().count()) && !text.chars().any(char::is_control)
        })
        .map(str::to_owned)
        .ok_or(InvalidArguments)
}

fn number_of(arguments: &Map<String, Value>, prefix: &str) -> Result<String, InvalidArguments> {
    let said = said(arguments.get("order_number"))?;
    actions::number(&said, prefix).ok_or(InvalidArguments)
}

fn wanted(lines: Option<&Value>) -> Result<Vec<Wanted>, InvalidArguments> {
    lines
        .and_then(Value::as_array)
        .filter(|lines| (1..=actions::MAX_LINES).contains(&lines.len()))
        .ok_or(InvalidArguments)?
        .iter()
        .map(|line| {
            let line = line
                .as_object()
                .filter(|line| line.len() == 2)
                .ok_or(InvalidArguments)?;
            let quantity = line
                .get("quantity")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .filter(|value| (1..=actions::MAX_QUANTITY).contains(value))
                .ok_or(InvalidArguments)?;
            Ok(Wanted::new(
                quantity,
                Item::Text(said(line.get("article"))?),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn every_command_is_described_and_accepts_what_it_describes() {
        for kind in KINDS.into_iter().chain(ASSISTANT_ONLY) {
            let tool = Proposable(kind);
            let described = tool.describe();
            assert_eq!(described.effect, Effect::Propose);
            assert!(!described.permissions.is_empty());
            let mut given = Map::new();
            for (key, schema) in tool.offer().2["properties"].as_object().unwrap() {
                let value = match key.as_str() {
                    "lines" => json!([{"article": "SPR-2001", "quantity": 4}]),
                    "due_on" => json!("2026-12-24"),
                    "country" => json!("DE"),
                    "quotation_number"
                    | "order_number"
                    | "purchase_order_number"
                    | "invoice_number" => json!("12"),
                    "assembly_order_number" => json!("3"),
                    "counted" | "minutes" => json!(12),
                    "codes" => json!(["SPR-2001"]),
                    "day" => json!("2026-12-24"),
                    "street" => json!("Beispielweg 1"),
                    "postal_code" => json!("12345"),
                    _ => schema["enum"]
                        .get(0)
                        .cloned()
                        .unwrap_or_else(|| json!("Beispiel")),
                };
                given.insert(key.clone(), value);
            }
            let command = tool
                .command(&given)
                .unwrap_or_else(|_| panic!("{}", described.name));
            assert_eq!(command.kind(), kind, "{}", described.name);
            given.insert("tenant_id".into(), json!("x"));
            assert!(tool.command(&given).is_err(), "{}", described.name);
        }
    }

    #[test]
    fn a_program_names_the_words_and_never_more_than_allowed() {
        let quotation = Proposable(Kind::SalesQuotation);
        let of = |lines: Value| {
            quotation.command(&arguments(json!({"customer": "KD-1001", "lines": lines})))
        };
        let command = of(json!([{"article": "SPR-2001", "quantity": 4}])).unwrap();
        assert_eq!(
            command,
            Command::Quotation {
                customer: Party::Name("KD-1001".into()),
                lines: vec![Wanted::new(4, Item::Text("SPR-2001".into()))],
            }
        );
        for lines in [
            json!([]),
            json!([{"article": "SPR-2001", "quantity": 0}]),
            json!([{"article": "SPR-2001", "quantity": 1_000_001}]),
            json!([{"article": "SPR-2001", "quantity": 1, "price": "0.01"}]),
            json!("SPR-2001"),
        ] {
            assert!(of(lines).is_err());
        }
    }

    #[test]
    fn administration_stays_out() {
        for kind in [
            Kind::AddUser,
            Kind::SetUserRoles,
            Kind::CompanyProfile,
            Kind::MasterDataImport,
            Kind::StockImport,
        ] {
            assert!(!KINDS.contains(&kind));
        }
    }
}
