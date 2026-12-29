//! The commands a model may prepare, the assistant's own and, for some of them, a person's own AI
//! program over MCP, with arguments it can name in plain words. Preparing stores a proposal and writes nothing; the person
//! confirms it in the Workspace. Users, roles, uploaded files and the company's letterhead stay out.
use super::{
    Answer, Kind,
    actions::{self, Amount, Command, Item, Party, Wanted},
    article_classes,
    article_list::{self, Listed},
    company,
    papers::{self, Paper},
    parts_list,
    process::{Language, Run},
    register::{ARTICLE_KINDS, ArticleFacts, Role},
    tagging,
    tools::InvalidArguments,
};
use crate::workspace::{intent::Catalog, owner::Owners, partner_notes};
use axum::http::{HeaderValue, StatusCode};
use nabs_identity::Scope;
use nabs_mcp::{Effect, Refusal, Tool as Description};
use nabs_values::Quantity;
use serde_json::{Map, Value, json};

/// One command a program may prepare for this person.
pub(in crate::workspace) struct Proposable(Kind);

const KINDS: [Kind; 28] = [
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
    Kind::MasterDataImport,
    Kind::PartnerRegistration,
    Kind::QuotationIssue,
    Kind::QuotationDecision,
    Kind::PurchaseOrderIssue,
    Kind::SupplierConfirmation,
    Kind::BillOfMaterials,
    Kind::OrderDeliveryDate,
    Kind::OrderRemainderCancellation,
    Kind::ReorderPurchaseOrders,
    Kind::AssemblyOrder,
    Kind::AssemblyCompletion,
    Kind::StockCorrection,
    Kind::WorkingTime,
    Kind::PartnerNote,
    Kind::RecordTagging,
    Kind::ArticleClasses,
];

/// Only for the assistant: the company's own letterhead stays in the house.
const ASSISTANT_ONLY: [Kind; 1] = [Kind::CompanyProfile];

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

/// A draft has no number yet.
const PAPER: &str = "Its number, or the ID of a draft from an earlier result";

fn described(mut schema: Value, description: &str) -> Value {
    schema["description"] = json!(description);
    schema
}

fn price(description: &str) -> Value {
    json!({
        "type": "string", "pattern": "^\\d{1,12}(\\.\\d{1,4})?$",
        "description": format!("{description}, for example 12.50"),
    })
}

fn text(description: &str, most: usize) -> Value {
    json!({"type": "string", "minLength": 1, "maxLength": most, "description": description})
}

fn lines(most: usize) -> Value {
    json!({
        "type": "array", "minItems": 1, "maxItems": most,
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

/// Lines of parts and stock, which may be measured: 2.35 M of a cable.
fn measured_lines(most: usize) -> Value {
    let mut lines = lines(most);
    lines["items"]["properties"]["quantity"] =
        json!({"type": "number", "exclusiveMinimum": 0, "maximum": actions::MAX_QUANTITY});
    lines["items"]["properties"]["unit"] = text(
        "The unit the article is counted in, for example M or KG; without it whole pieces",
        16,
    );
    lines
}

/// What a program may state about a new article.
fn article_properties() -> Value {
    json!({
        "sku": text("The new article number", 32),
        "name": text("Its name", 120),
        "kind": {
            "type": "string", "enum": ARTICLE_KINDS.map(|(kind, ..)| kind),
            "description": "Only if the person or a paper says it. service: own work, never bought or stocked",
        },
        "unit": {
            "type": "string", "enum": ["EA", "M", "KG", "H", "LS"],
            "description": "What it is counted in and its prices are for: a piece, metres, kilograms, or an hour or flat rate of a service",
        },
        "sales_price": price("What customers pay for one unit"),
        "purchase_price": price("What the supplier asks for one unit"),
        "supplier": text("The supplier's code or name", 120),
        "lead_time_days": {"type": "integer", "minimum": 0, "maximum": 3650},
        "supplier_article_number": text("The supplier's own article number", 64),
        "class": text("The company's class, e.g. Motor; an unknown one is answered with those there are", 120),
        "attributes": {
            "type": "array", "minItems": 1, "maxItems": 16,
            "description": "Values of the class's attributes",
            "items": {
                "type": "object",
                "properties": {
                    "name": text("The attribute", 120),
                    "value": text("The value with its unit, e.g. 2 kW", 200),
                },
                "required": ["name", "value"],
                "additionalProperties": false,
            },
        },
        "tags": {"type": "array", "minItems": 1, "maxItems": 20, "items": text("Without #", 40)},
    })
}

fn listed(articles: Option<&Value>) -> Result<Vec<Listed>, InvalidArguments> {
    let properties = article_properties();
    articles
        .and_then(Value::as_array)
        .filter(|articles| (1..=article_list::MAX_ARTICLES).contains(&articles.len()))
        .ok_or(InvalidArguments)?
        .iter()
        .map(|article| {
            let article = article
                .as_object()
                .filter(|article| article.keys().all(|key| properties.get(key).is_some()))
                .ok_or(InvalidArguments)?;
            Ok(Listed {
                sku: said(article.get("sku"))?,
                name: optional(article, "name")?.unwrap_or_default(),
                facts: facts(article)?,
            })
        })
        .collect()
}

/// What a parts list to compare looks like.
pub(super) fn parts_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "lines": measured_lines(parts_list::MAX_LINES),
            "assembly": text("SKU of the assembly it belongs to, to compare its bill of materials", 120),
        },
        "required": ["lines"],
        "additionalProperties": false,
    })
}

/// The assembly and the lines such a list names.
pub(super) fn parts(arguments: &Map<String, Value>) -> Option<(Option<String>, Vec<Wanted>)> {
    if arguments
        .keys()
        .any(|key| !["lines", "assembly"].contains(&key.as_str()))
    {
        return None;
    }
    let assembly = optional(arguments, "assembly").ok()?;
    let lines = measured(arguments.get("lines"), parts_list::MAX_LINES).ok()?;
    Some((assembly, lines))
}

impl Proposable {
    /// Name, purpose, properties and the required ones.
    fn shape(&self) -> (&'static str, &'static str, Value, &'static [&'static str]) {
        match self.0 {
            Kind::SalesQuotation => (
                "propose_quotation",
                "A draft quotation at today's sales prices.",
                json!({"customer": text("The customer's code or exact name", 120), "lines": lines(actions::MAX_LINES)}),
                &["customer", "lines"],
            ),
            Kind::StockPurchaseOrder => (
                "propose_stock_purchase",
                "A draft purchase order for stock from one supplier.",
                json!({"supplier": text("The supplier's code or exact name", 120), "lines": measured_lines(actions::MAX_LINES)}),
                &["supplier", "lines"],
            ),
            Kind::SalesOrderFromQuotation => (
                "propose_order_from_quotation",
                "The confirmed Sales order from an accepted quotation; no further step confirms it.",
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
                "Book what arrived of an issued purchase order: what was counted, or everything \
                 still open.",
                json!({
                    "purchase_order_number": text("The number as the person or a result gives it", 24),
                    "lines": described(
                        measured_lines(actions::MAX_LINES),
                        "Only if not everything arrived: the articles with how much did",
                    ),
                }),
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
                "A new article as a draft. Search first whether it already exists. Give only what \
                 the person or a paper says; prices are net in EUR.",
                article_properties(),
                &["sku", "name"],
            ),
            Kind::MasterDataImport => (
                "propose_articles",
                "Several new articles, confirmed as one, or changes to existing ones: supplier, \
                 purchase price, lead time, class, attributes and tags; nothing else changes \
                 there. Give only what the person or a paper says; prices are net in EUR; a new \
                 supplier needs its lead time.",
                json!({"articles": {
                    "type": "array", "minItems": 1, "maxItems": article_list::MAX_ARTICLES,
                    "items": {
                        "type": "object",
                        "properties": article_properties(),
                        "required": ["sku"],
                        "additionalProperties": false,
                    },
                }}),
                &["articles"],
            ),
            Kind::QuotationIssue => (
                "propose_quotation_issue",
                "Issue a draft quotation or its next version: it gets its number and is fixed. \
                 Nothing is sent.",
                json!({
                    "quotation": text(PAPER, 36),
                    "valid_until": {
                        "type": "string", "format": "date",
                        "description": "The last day the customer can accept it",
                    },
                }),
                &["quotation", "valid_until"],
            ),
            Kind::QuotationDecision => (
                "propose_quotation_decision",
                "Record that the customer accepted or declined an issued quotation. Only when \
                 the customer said so.",
                json!({
                    "quotation": text(PAPER, 36),
                    "decision": {"type": "string", "enum": ["accepted", "declined"]},
                }),
                &["quotation", "decision"],
            ),
            Kind::PurchaseOrderIssue => (
                "propose_purchase_order_issue",
                "Issue a draft purchase order: it gets its number and the warehouse expects the \
                 goods. Nothing is sent.",
                json!({"purchase_order": text(PAPER, 36)}),
                &["purchase_order"],
            ),
            Kind::SupplierConfirmation => (
                "propose_supplier_date",
                "Record the delivery date the supplier confirmed for an issued purchase order.",
                json!({
                    "purchase_order": text(PAPER, 36),
                    "delivery_date": {"type": "string", "format": "date"},
                    "reference": text("The number of the supplier's confirmation", 64),
                }),
                &["purchase_order", "delivery_date"],
            ),
            Kind::BillOfMaterials => (
                "propose_bill_of_materials",
                "The draft bill of materials of an article, all lines at once, each in whole \
                 pieces or in the unit its article is counted in, such as 2.35 M per piece. \
                 Create missing articles first; a service is no part. A person releases it.",
                json!({
                    "article": text("SKU of the article that is built", 120),
                    "lines": measured_lines(parts_list::MAX_LINES),
                }),
                &["article", "lines"],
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
            Kind::PartnerNote => (
                "propose_partner_note",
                "A note on a customer or supplier: what was said or agreed. With remind_on it \
                 comes back to the person on that day: use it for \"remind me to ask them\".",
                json!({
                    "partner": text("Code or name of the customer or supplier", 120),
                    "text": text("The note in the person's words", partner_notes::MAX_TEXT),
                    "remind_on": {"type": "string", "format": "date"},
                }),
                &["partner", "text"],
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
            Kind::ArticleClasses => (
                "propose_article_classes",
                "New article classes (Artikelklassen) with their attributes, all in one \
                 proposal. An attribute the company has under that name is reused, a missing one \
                 is created with the class. Look at article_classes first. Later the class is \
                 given to articles.",
                article_classes::properties(),
                &["classes"],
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
                lines: wanted(arguments.get("lines"), actions::MAX_LINES)?,
            },
            Kind::StockPurchaseOrder => Command::StockPurchase {
                supplier: of("supplier")?,
                lines: measured(arguments.get("lines"), actions::MAX_LINES)?,
            },
            Kind::GoodsReceipt => Command::Receipt {
                number: actions::number(&of("purchase_order_number")?, "PO-")
                    .ok_or(InvalidArguments)?,
                lines: match arguments.get("lines") {
                    Some(lines) => measured(Some(lines), actions::MAX_LINES)?,
                    None => Vec::new(),
                },
            },
            Kind::ArticleRegistration => {
                let (sku, name, facts) = (of("sku")?, of("name")?, facts(arguments)?);
                // Class, attributes, tags and a unit it is measured in are set together with the
                // article by the import.
                if facts.describes() || facts.measured().is_some() {
                    Command::NewArticles(vec![Listed { sku, name, facts }])
                } else {
                    Command::NewArticle {
                        sku,
                        name,
                        facts: Box::new(facts),
                    }
                }
            }
            Kind::MasterDataImport => Command::NewArticles(listed(arguments.get("articles"))?),
            Kind::QuotationIssue => Command::QuotationIssue {
                quotation: Paper::parse(&of("quotation")?, "SQ-").ok_or(InvalidArguments)?,
                until: papers::day(&of("valid_until")?).ok_or(InvalidArguments)?,
            },
            Kind::QuotationDecision => Command::QuotationDecision {
                quotation: Paper::parse(&of("quotation")?, "SQ-").ok_or(InvalidArguments)?,
                accepted: match of("decision")?.as_str() {
                    "accepted" => true,
                    "declined" => false,
                    _ => return Err(InvalidArguments),
                },
            },
            Kind::PurchaseOrderIssue => Command::PurchaseOrderIssue(
                Paper::parse(&of("purchase_order")?, "PO-").ok_or(InvalidArguments)?,
            ),
            Kind::SupplierConfirmation => Command::SupplierDate {
                purchase_order: Paper::parse(&of("purchase_order")?, "PO-")
                    .ok_or(InvalidArguments)?,
                day: papers::day(&of("delivery_date")?).ok_or(InvalidArguments)?,
                reference: optional(arguments, "reference")?
                    .map(|number| (number.chars().count() <= 64).then_some(number))
                    .map(|number| number.ok_or(InvalidArguments))
                    .transpose()?,
            },
            Kind::BillOfMaterials => Command::BillOfMaterials {
                of: of("article")?,
                lines: measured(arguments.get("lines"), parts_list::MAX_LINES)?,
            },
            Kind::PartnerRegistration => Command::Partner {
                role: match of("role")?.as_str() {
                    "customer" => Role::Customer,
                    "supplier" => Role::Supplier,
                    _ => return Err(InvalidArguments),
                },
                name: Some(of("name")?),
                contact: optional(arguments, "contact")?,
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
            Kind::ArticleClasses => Command::ArticleClasses(article_classes::validate(arguments)?),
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

fn optional(arguments: &Map<String, Value>, key: &str) -> Result<Option<String>, InvalidArguments> {
    let given = arguments.get(key);
    given.map(|value| said(Some(value))).transpose()
}

/// What a program states about a new article. A service is own work: it has a price per hour or
/// flat rate and no supplier; everything else is counted in pieces, metres or kilograms.
/// Attributes with their values, each on one line.
fn pairs(attributes: Option<&Value>) -> Result<Vec<(String, String)>, InvalidArguments> {
    let Some(attributes) = attributes else {
        return Ok(Vec::new());
    };
    attributes
        .as_array()
        .filter(|attributes| (1..=16).contains(&attributes.len()))
        .ok_or(InvalidArguments)?
        .iter()
        .map(|pair| {
            let line = |key: &str| {
                said(pair.get(key))
                    .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
            };
            Ok((line("name")?, line("value")?))
        })
        .collect()
}

fn facts(arguments: &Map<String, Value>) -> Result<ArticleFacts, InvalidArguments> {
    let choice = |key: &str, known: &[&'static str]| match optional(arguments, key)? {
        Some(said) => known
            .iter()
            .copied()
            .find(|known| *known == said)
            .map(Some)
            .ok_or(InvalidArguments),
        None => Ok(None),
    };
    let price = |key: &str| {
        optional(arguments, key)?
            .map(|said| canonical_price(&said).ok_or(InvalidArguments))
            .transpose()
    };
    let facts = ArticleFacts {
        kind: choice("kind", &ARTICLE_KINDS.map(|(kind, ..)| kind))?,
        unit: choice("unit", &["EA", "M", "KG", "H", "LS"])?,
        sales_price: price("sales_price")?,
        price: price("purchase_price")?,
        supplier: optional(arguments, "supplier")?,
        number: optional(arguments, "supplier_article_number")?,
        lead_time_days: arguments
            .get("lead_time_days")
            .map(|days| {
                days.as_u64()
                    .filter(|days| *days <= 3650)
                    .and_then(|days| u32::try_from(days).ok())
                    .ok_or(InvalidArguments)
            })
            .transpose()?,
        class: optional(arguments, "class")?,
        attributes: pairs(arguments.get("attributes"))?,
        tags: match arguments.get("tags") {
            None => Vec::new(),
            Some(tags) => tags
                .as_array()
                .filter(|tags| (1..=20).contains(&tags.len()))
                .ok_or(InvalidArguments)?
                .iter()
                .map(|tag| super::tagging::nabs_tag(&said(Some(tag))?).ok_or(InvalidArguments))
                .collect::<Result<_, _>>()?,
        },
        ..ArticleFacts::default()
    };
    let service = facts.kind == Some("service");
    let fits = if service {
        !matches!(facts.unit, Some("EA" | "M" | "KG"))
            && (facts.unit.is_some() || facts.sales_price.is_none())
            && facts.price.is_none()
            && facts.supplier.is_none()
    } else {
        !matches!(facts.unit, Some("H" | "LS"))
    };
    fits.then_some(facts).ok_or(InvalidArguments)
}

/// "12.50" as Master Data writes it: "12.5".
fn canonical_price(said: &str) -> Option<String> {
    let (whole, fraction) = said.split_once('.').unwrap_or((said, ""));
    let digits = |part: &str| part.bytes().all(|b| b.is_ascii_digit());
    if whole.is_empty()
        || whole.len() > 12
        || fraction.len() > 4
        || said.ends_with('.')
        || !digits(whole)
        || !digits(fraction)
    {
        return None;
    }
    let whole = match whole.trim_start_matches('0') {
        "" => "0",
        whole => whole,
    };
    Some(match fraction.trim_end_matches('0') {
        "" => whole.to_owned(),
        fraction => format!("{whole}.{fraction}"),
    })
}

fn number_of(arguments: &Map<String, Value>, prefix: &str) -> Result<String, InvalidArguments> {
    let said = said(arguments.get("order_number"))?;
    actions::number(&said, prefix).ok_or(InvalidArguments)
}

/// Lines in whole pieces.
fn wanted(lines: Option<&Value>, most: usize) -> Result<Vec<Wanted>, InvalidArguments> {
    let measured = measured(lines, most)?;
    let named = |line: &Value| line.get("unit").is_some();
    if lines
        .and_then(Value::as_array)
        .is_some_and(|lines| lines.iter().any(named))
    {
        return Err(InvalidArguments);
    }
    Ok(measured)
}

/// Lines in whole pieces, or in the unit each names.
fn measured(lines: Option<&Value>, most: usize) -> Result<Vec<Wanted>, InvalidArguments> {
    lines
        .and_then(Value::as_array)
        .filter(|lines| (1..=most).contains(&lines.len()))
        .ok_or(InvalidArguments)?
        .iter()
        .map(|line| {
            let known = |key: &String| ["article", "quantity", "unit"].contains(&key.as_str());
            let line = line
                .as_object()
                .filter(|line| line.keys().all(known))
                .ok_or(InvalidArguments)?;
            let quantity = amount(
                line.get("quantity").ok_or(InvalidArguments)?,
                optional(line, "unit")?,
            )?;
            Ok(Wanted::of(quantity, Item::Text(said(line.get("article"))?)))
        })
        .collect()
}

fn amount(value: &Value, unit: Option<String>) -> Result<Amount, InvalidArguments> {
    let unit = unit.map(|unit| {
        super::register::unit_code(&unit).map_or_else(|| unit.to_uppercase(), str::to_owned)
    });
    let Some(unit) = unit.filter(|unit| unit != "EA") else {
        return value
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| (1..=actions::MAX_QUANTITY).contains(value))
            .map(Amount::Pieces)
            .ok_or(InvalidArguments);
    };
    // The number as it was written, never as a binary fraction: 2.35, and 7.0 as 7.
    let value = value.as_number().ok_or(InvalidArguments)?.to_string();
    let value = value.strip_suffix(".0").unwrap_or(&value);
    Quantity::parse(value, &unit)
        .ok()
        .filter(|quantity| {
            nabs_stock_steps::from_quantity(quantity, "EA").is_some_and(|steps| steps > 0)
        })
        .map(Amount::Measure)
        .ok_or(InvalidArguments)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn every_command_is_described_and_accepts_what_it_describes() {
        // The UI shows only the commands of the contract.
        let contract = include_str!("../../../../../contracts/openapi/registry-v1.yaml");
        for kind in KINDS.into_iter().chain(ASSISTANT_ONLY) {
            let name = json!(kind);
            assert!(contract.contains(&format!("\n          - {}\n", name.as_str().unwrap())));
            let tool = Proposable(kind);
            let described = tool.describe();
            assert_eq!(described.effect, Effect::Propose);
            assert!(!described.permissions.is_empty());
            let mut given = Map::new();
            for (key, schema) in tool.offer().2["properties"].as_object().unwrap() {
                let value = match key.as_str() {
                    "lines" => json!([{"article": "SPR-2001", "quantity": 4}]),
                    "articles" => json!([{"sku": "NM-1", "name": "Teil", "sales_price": "12.50"}]),
                    "classes" => json!([{"name": "Motor", "attributes": [
                        {"name": "Nennspannung", "type": "number", "unit": "V"}]}]),
                    "remind_on" => json!(nabs_company_day::today().to_string()),
                    "due_on" | "valid_until" | "delivery_date" => json!("2026-12-24"),
                    "quotation" | "purchase_order" => json!("12"),
                    "sales_price" => json!("12.50"),
                    // Its own test covers what does not go together.
                    "kind" | "unit" => continue,
                    // With these an article goes the way of a list; tests/actions.rs covers it.
                    "class" | "attributes" | "tags" => continue,
                    "purchase_price" => json!("7.25"),
                    "lead_time_days" => json!(14),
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
    fn a_part_is_counted_or_measured() {
        let parts = Proposable(Kind::BillOfMaterials);
        let of = |quantity: Value, unit: Value| {
            let mut line = json!({"article": "PRT-1", "quantity": quantity});
            if !unit.is_null() {
                line["unit"] = unit;
            }
            match parts.command(&arguments(json!({"article": "LAMP-1", "lines": [line]}))) {
                Ok(Command::BillOfMaterials { mut lines, .. }) => {
                    lines.pop().map(|line| line.parts().0.said("EA"))
                }
                _ => None,
            }
        };
        for (quantity, unit, read) in [
            (json!(2.35), json!("M"), Some("2.35 M")),
            (json!(7.0), json!("kg"), Some("7 KG")),
            (json!(100), json!("Meter"), Some("100 M")),
            (json!(4), json!("EA"), Some("4 EA")),
            (json!(4), Value::Null, Some("4 EA")),
            (json!(2.35), Value::Null, None),
            (json!(2.3505), json!("M"), None),
            (json!(0), json!("M"), None),
            (json!(1_000_001), json!("M"), None),
        ] {
            assert_eq!(
                of(quantity.clone(), unit.clone()).as_deref(),
                read,
                "{quantity} {unit}"
            );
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
            json!([{"article": "SPR-2001", "quantity": 2.35, "unit": "M"}]),
            json!("SPR-2001"),
        ] {
            assert!(of(lines).is_err());
        }
    }

    #[test]
    fn a_new_article_says_what_goes_together() {
        let article = Proposable(Kind::ArticleRegistration);
        let of = |more: Value| {
            let mut given = arguments(json!({"sku": "NM-1", "name": "Teil"}));
            given.extend(arguments(more));
            article.command(&given).is_ok()
        };
        assert!(of(json!({})));
        assert!(of(
            json!({"kind": "bought_in_part", "purchase_price": "7.25", "supplier": "SUP-A"})
        ));
        assert!(of(
            json!({"kind": "service", "unit": "H", "sales_price": "95.00"})
        ));
        for wrong in [
            json!({"kind": "service", "sales_price": "95"}),
            json!({"kind": "service", "unit": "H", "supplier": "SUP-A"}),
            json!({"kind": "goods", "unit": "H"}),
            json!({"kind": "gadget"}),
            json!({"sales_price": "95,00"}),
            json!({"sales_price": 95}),
        ] {
            assert!(!of(wrong.clone()), "{wrong}");
        }
        for (said, kept) in [
            ("12.50", "12.5"),
            ("007", "7"),
            ("0.10", "0.1"),
            ("3.000", "3"),
        ] {
            assert_eq!(canonical_price(said).as_deref(), Some(kept));
        }
    }

    #[test]
    fn administration_stays_out() {
        for kind in [
            Kind::AddUser,
            Kind::SetUserRoles,
            Kind::CompanyProfile,
            Kind::StockImport,
        ] {
            assert!(!KINDS.contains(&kind));
        }
    }
}
