//! Commands the assistant prepares and a person confirms: a quotation, an order from a
//! quotation, purchase orders for the missing parts of an order, a goods receipt, a
//! shipment, a stock correction, cancelling the open rest of an order, purchase orders for stock and applying an uploaded import. Preparing only reads, with the caller's own credentials, through the same typed
//! tools as an answer. The result is the exact owner request a confirmation will send and a
//! summary of what it does; nothing is written to an owner here.
use super::{
    amount, article_classes,
    article_list::{self, Listed},
    assembly,
    company::{self, Address},
    confirmation, delivery, mail, offer,
    papers::{self, Paper},
    partner_note, parts_list,
    process::{Language, Run, chosen, de_date, minus, part, quantity, text},
    register::{self, ArticleFacts, Attached, Like, Role},
    service_case::{self, Reported},
    stock,
    tagging::{self, Subject},
    tools::{InvalidArguments, Outcome, Tool, order_number},
    working_time,
};
use crate::workspace::{
    intent::{self, Catalog},
    owner::{Owner, Owners},
};
use axum::http::StatusCode;
use nabs_values::{Money, Quantity, Rounding, UnitPrice, line_net};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use time::Date;
use uuid::Uuid;

pub(super) const MAX_LINES: usize = 50;
pub(super) const MAX_QUANTITY: u32 = 1_000_000;
const MAX_NAME_CHARS: usize = 120;

/// What a prepared command does, in the owner's terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::workspace) enum Kind {
    SalesQuotation,
    /// The draft of an order a customer sent by mail without a quotation of ours.
    SalesOrder,
    SalesOrderFromQuotation,
    PurchaseOrderDrafts,
    GoodsReceipt,
    Shipment,
    /// Apply a checked spreadsheet import; prepared only for the file the person selected.
    MasterDataImport,
    /// Book a counted quantity of one article as a stock correction (or its opening stock).
    StockCorrection,
    /// Apply a checked spreadsheet of opening or counted stock the person selected.
    StockImport,
    /// Cancel what is still open of a partly shipped Sales order.
    OrderRemainderCancellation,
    /// Set the delivery date of a Sales order to the date proposed from material.
    OrderDeliveryDate,
    /// Save the reorder proposal as purchase orders for stock.
    ReorderPurchaseOrders,
    /// A purchase order for stock with the lines the person stated.
    StockPurchaseOrder,
    /// Send an issued quotation to the customer by mail.
    QuotationMail,
    /// Send the confirmation of an order to the customer by mail.
    SalesOrderMail,
    InvoiceMail,
    /// Send an issued purchase order to the supplier by mail.
    PurchaseOrderMail,
    AddUser,
    SetUserRoles,
    SupplierConfirmation,
    /// Build pieces of a Sales order line from its released bill of materials.
    AssemblyOrder,
    /// Report what an assembly order finished.
    AssemblyCompletion,
    /// Register a new Article, from words or from the text of a file.
    ArticleRegistration,
    /// Register a new customer or supplier.
    PartnerRegistration,
    /// Add a tag to Articles or partners the person named.
    RecordTagging,
    ArticleClasses,
    /// Change the address of the company's own letterhead.
    CompanyProfile,
    /// Open a service case for a delivered product.
    ServiceCase,
    /// Start, stop, add or correct the person's own working time.
    WorkingTime,
    /// Note something on a customer or supplier, with a day to be reminded on.
    PartnerNote,
    /// Issue a draft quotation.
    QuotationIssue,
    /// Record that the customer accepted or declined a quotation.
    QuotationDecision,
    /// Issue a draft purchase order.
    PurchaseOrderIssue,
    /// Create the draft of a bill of materials with its lines.
    BillOfMaterials,
}

impl Kind {
    pub(in crate::workspace) fn method(self) -> axum::http::Method {
        if matches!(self, Self::SetUserRoles | Self::CompanyProfile) {
            axum::http::Method::PUT
        } else {
            axum::http::Method::POST
        }
    }

    pub(super) const fn catalog(self) -> Catalog {
        match self {
            Self::SalesQuotation => Catalog::QuotationDraft,
            Self::SalesOrder => Catalog::OrderDraft,
            Self::SalesOrderFromQuotation => Catalog::QuotationConversion,
            Self::PurchaseOrderDrafts => Catalog::PurchaseDrafts,
            Self::GoodsReceipt => Catalog::GoodsReceipt,
            Self::Shipment => Catalog::Shipment,
            Self::MasterDataImport => Catalog::MasterDataImport,
            Self::StockCorrection => Catalog::StockCorrection,
            Self::StockImport => Catalog::StockImport,
            Self::OrderRemainderCancellation => Catalog::OrderRemainderCancellation,
            Self::OrderDeliveryDate => Catalog::OrderDeliveryDate,
            Self::ReorderPurchaseOrders | Self::StockPurchaseOrder => Catalog::StockPurchase,
            Self::QuotationMail => Catalog::QuotationMail,
            Self::SalesOrderMail => Catalog::OrderMail,
            Self::InvoiceMail => Catalog::InvoiceMail,
            Self::PurchaseOrderMail => Catalog::PurchaseOrderMail,
            Self::AddUser | Self::SetUserRoles => Catalog::ManageUsers,
            Self::SupplierConfirmation => Catalog::SupplierConfirmation,
            Self::AssemblyOrder => Catalog::AssemblyOrder,
            Self::AssemblyCompletion => Catalog::AssemblyCompletion,
            Self::ArticleRegistration => Catalog::ArticleRegistration,
            Self::PartnerRegistration => Catalog::PartnerRegistration,
            Self::RecordTagging => Catalog::RecordTagging,
            Self::ArticleClasses => Catalog::ArticleClasses,
            Self::CompanyProfile => Catalog::CompanyProfile,
            Self::ServiceCase => Catalog::ServiceCase,
            Self::WorkingTime => Catalog::WorkingTime,
            Self::PartnerNote => Catalog::Partner,
            Self::QuotationIssue => Catalog::QuotationIssue,
            Self::QuotationDecision => Catalog::QuotationDecision,
            Self::PurchaseOrderIssue => Catalog::PurchaseOrderIssue,
            Self::BillOfMaterials => Catalog::BillOfMaterials,
        }
    }

    /// The service that executes the command.
    pub(in crate::workspace) const fn owner(self) -> Owner {
        match self {
            Self::SalesQuotation
            | Self::SalesOrder
            | Self::SalesOrderFromQuotation
            | Self::OrderRemainderCancellation
            | Self::OrderDeliveryDate
            | Self::QuotationIssue
            | Self::QuotationDecision => Owner::Sales,
            Self::SupplierConfirmation
            | Self::PurchaseOrderIssue
            | Self::PurchaseOrderDrafts
            | Self::ReorderPurchaseOrders
            | Self::StockPurchaseOrder => Owner::Procurement,
            Self::GoodsReceipt
            | Self::Shipment
            | Self::StockCorrection
            | Self::StockImport
            | Self::ServiceCase => Owner::Inventory,
            Self::MasterDataImport
            | Self::ArticleRegistration
            | Self::PartnerRegistration
            | Self::RecordTagging
            | Self::ArticleClasses
            | Self::CompanyProfile => Owner::MasterData,
            Self::QuotationMail
            | Self::SalesOrderMail
            | Self::InvoiceMail
            | Self::PurchaseOrderMail => Owner::Documents,
            Self::AddUser | Self::SetUserRoles | Self::WorkingTime | Self::PartnerNote => {
                Owner::Registry
            }
            Self::AssemblyOrder | Self::AssemblyCompletion | Self::BillOfMaterials => {
                Owner::Manufacturing
            }
        }
    }

    /// The owner's write permission; the owner checks it again when the command is sent.
    pub(in crate::workspace) const fn permission(self) -> &'static str {
        self.catalog().permissions()[0]
    }

    /// Every owner the preparation reads from and the owner that executes.
    pub(super) fn served(self, owners: &Owners) -> bool {
        let needed: &[Owner] = match self {
            Self::SalesQuotation | Self::SalesOrder => {
                &[Owner::MasterData, Owner::Sales, Owner::Manufacturing]
            }
            Self::SalesOrderFromQuotation | Self::QuotationDecision => &[Owner::Sales],
            Self::QuotationIssue => &[Owner::Sales, Owner::MasterData],
            Self::PurchaseOrderIssue => &[Owner::Procurement, Owner::MasterData],
            Self::BillOfMaterials => &[Owner::MasterData, Owner::Manufacturing],
            Self::PurchaseOrderDrafts => &[Owner::Sales, Owner::Procurement],
            Self::GoodsReceipt => &[Owner::Procurement, Owner::Inventory],
            Self::Shipment => &[Owner::Sales, Owner::Inventory],
            Self::MasterDataImport
            | Self::ArticleRegistration
            | Self::PartnerRegistration
            | Self::RecordTagging
            | Self::ArticleClasses
            | Self::CompanyProfile => &[Owner::MasterData],
            Self::StockCorrection | Self::ServiceCase => &[Owner::MasterData, Owner::Inventory],
            Self::StockImport => &[Owner::Inventory],
            Self::OrderRemainderCancellation => &[Owner::Sales],
            Self::OrderDeliveryDate => &[Owner::Sales, Owner::Procurement],
            Self::ReorderPurchaseOrders => &[Owner::Procurement],
            Self::StockPurchaseOrder => &[Owner::MasterData, Owner::Procurement],
            Self::QuotationMail | Self::SalesOrderMail | Self::InvoiceMail => {
                &[Owner::Sales, Owner::MasterData, Owner::Documents]
            }
            Self::PurchaseOrderMail => &[Owner::Procurement, Owner::MasterData, Owner::Documents],
            Self::AddUser | Self::SetUserRoles => &[],
            Self::WorkingTime => return owners.time().is_some(),
            Self::PartnerNote => return owners.notes().is_some(),
            Self::SupplierConfirmation => &[Owner::Procurement],
            Self::AssemblyOrder => &[Owner::Sales, Owner::Inventory, Owner::Manufacturing],
            Self::AssemblyCompletion => &[Owner::Inventory, Owner::Manufacturing],
        };
        needed.iter().all(|owner| owners.serves(*owner))
    }

    fn action(self) -> (&'static str, &'static str) {
        match self {
            Self::AddUser | Self::SetUserRoles => ("manage users", "Benutzer verwalten"),
            Self::SupplierConfirmation => (
                "record supplier confirmations",
                "Auftragsbestätigungen erfassen",
            ),
            Self::SalesQuotation => ("create quotations", "Angebote anlegen"),
            Self::SalesOrder => ("create orders", "Aufträge anlegen"),
            Self::SalesOrderFromQuotation => (
                "turn quotations into orders",
                "Angebote in Aufträge umwandeln",
            ),
            Self::PurchaseOrderDrafts => ("create purchase orders", "Bestellungen anlegen"),
            Self::GoodsReceipt => ("book goods receipts", "Wareneingänge buchen"),
            Self::Shipment => ("ship orders", "Aufträge ausliefern"),
            Self::MasterDataImport => ("import master data", "Stammdaten importieren"),
            Self::StockCorrection => ("correct stock", "Bestände korrigieren"),
            Self::StockImport => ("import stock", "Bestände importieren"),
            Self::OrderRemainderCancellation => (
                "cancel the open rest of orders",
                "offene Restmengen von Aufträgen stornieren",
            ),
            Self::OrderDeliveryDate => (
                "change the delivery date of orders",
                "Liefertermine von Aufträgen ändern",
            ),
            Self::ReorderPurchaseOrders | Self::StockPurchaseOrder => (
                "create purchase orders for stock",
                "Lagerbestellungen anlegen",
            ),
            Self::QuotationMail => ("send quotations by mail", "Angebote per E-Mail senden"),
            Self::SalesOrderMail => (
                "send order confirmations by mail",
                "Auftragsbestätigungen per E-Mail senden",
            ),
            Self::InvoiceMail => ("send invoices by mail", "Rechnungen per E-Mail senden"),
            Self::PurchaseOrderMail => (
                "send purchase orders by mail",
                "Bestellungen per E-Mail senden",
            ),
            Self::AssemblyOrder => ("create assembly orders", "Montageaufträge anlegen"),
            Self::AssemblyCompletion => ("report assemblies as finished", "Montagen fertigmelden"),
            Self::ArticleRegistration => ("create articles", "Artikel anlegen"),
            Self::PartnerRegistration => (
                "create customers or suppliers",
                "Kunden oder Lieferanten anlegen",
            ),
            Self::RecordTagging => ("tag records", "Datensätze taggen"),
            Self::ArticleClasses => ("define article classes", "Artikelklassen anlegen"),
            Self::ServiceCase => ("open service cases", "Servicefälle anlegen"),
            Self::WorkingTime => ("record working time", "Arbeitszeiten erfassen"),
            Self::PartnerNote => (
                "note something on a customer or supplier",
                "Notizen zu Kunden oder Lieferanten festhalten",
            ),
            Self::QuotationIssue => ("issue quotations", "Angebote ausgeben"),
            Self::QuotationDecision => (
                "record what customers decide",
                "Entscheidungen zu Angeboten festhalten",
            ),
            Self::PurchaseOrderIssue => ("issue purchase orders", "Bestellungen auslösen"),
            Self::BillOfMaterials => ("draft bills of materials", "Stücklisten entwerfen"),
            Self::CompanyProfile => (
                "edit the company profile",
                "Änderungen am Firmenprofil machen",
            ),
        }
    }
}

/// The exact owner request a confirmation sends, with what it does in words.
pub(in crate::workspace) struct Prepared {
    pub(in crate::workspace) kind: Kind,
    /// A path of the owner's public API.
    pub(in crate::workspace) path: String,
    /// The request body, with a fresh command or record ID as its idempotency key.
    pub(in crate::workspace) body: Value,
    pub(in crate::workspace) summary: String,
    /// The facts of the summary for a client to show: customer or supplier, lines, totals.
    pub(in crate::workspace) details: Value,
}

/// One of several records a name matched; the person picks, the assistant never guesses.
#[derive(Serialize)]
pub(in crate::workspace) struct Candidate {
    resource: &'static str,
    id: String,
    label: String,
    name: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Party {
    Name(String),
    Id(Uuid),
    /// Not known yet; the text is what the quotation is about.
    Open(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Item {
    Text(String),
}

/// How much of an article: whole pieces, or a measure in the unit the article is counted in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Amount {
    Pieces(u32),
    Measure(Quantity),
}

impl Amount {
    pub(super) fn wire(&self) -> Value {
        match self {
            Self::Pieces(pieces) => count(*pieces),
            Self::Measure(quantity) => json!(quantity),
        }
    }

    /// "4 pcs" with the word for pieces, or "2.35 M".
    pub(super) fn said(&self, piece: &str) -> String {
        match self {
            Self::Pieces(pieces) => format!("{pieces} {piece}"),
            Self::Measure(quantity) => quantity.to_string(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Wanted {
    quantity: Amount,
    item: Item,
}

impl Wanted {
    pub(super) fn new(quantity: u32, item: Item) -> Self {
        Self::of(Amount::Pieces(quantity), item)
    }

    pub(super) fn of(quantity: Amount, item: Item) -> Self {
        Self { quantity, item }
    }

    pub(super) fn parts(self) -> (Amount, Item) {
        (self.quantity, self.item)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Command {
    Quotation {
        customer: Party,
        lines: Vec<Wanted>,
    },
    /// The draft of an order without a quotation, read from a mail.
    Order {
        customer: Party,
        lines: Vec<Wanted>,
    },
    Conversion(String),
    PurchaseDrafts(String),
    /// What arrived of a purchase order; without lines everything still open.
    Receipt {
        number: String,
        lines: Vec<Wanted>,
    },
    Shipment(String),
    Import(Uuid),
    /// A count of one article; the reason is the person's own sentence.
    StockCorrection {
        item: Item,
        counted: u32,
        reason: String,
    },
    StockImport(Uuid),
    /// The open rest of an order; the reason is the person's own sentence.
    Remainder {
        number: String,
        reason: String,
    },
    /// When an order can be delivered, and setting its delivery date to that day.
    DeliveryDate(String),
    /// Buy what is below its minimum stock.
    Reorder,
    /// "Order 5 NM-1000 from SUP-A": a purchase order for stock.
    StockPurchase {
        supplier: String,
        lines: Vec<Wanted>,
    },
    /// "Send quotation SQ-12 to the customer".
    QuotationMail(String),
    /// "Send the order confirmation SO-42 to the customer".
    OrderMail(String),
    InvoiceMail(String),
    /// "Send purchase order PO-7 to the supplier".
    PurchaseOrderMail(String),
    /// "Create assembly for order 42": the order's line with a bill of materials.
    Assembly(String),
    /// "Complete assembly 7": what its reserved components allow.
    AssemblyCompletion(String),
    /// A new Article: SKU and name as said, or read from an attached file.
    Article {
        sku: Option<String>,
        name: Option<String>,
        attached: Option<Attached>,
    },
    /// A new Article with what a program knows about it, stated rather than read from a file.
    NewArticle {
        sku: String,
        name: String,
        facts: Box<ArticleFacts>,
    },
    /// Issue a draft quotation, valid until a day.
    QuotationIssue {
        quotation: Paper,
        until: Date,
    },
    QuotationDecision {
        quotation: Paper,
        accepted: bool,
    },
    PurchaseOrderIssue(Paper),
    /// The delivery date a supplier confirmed for all of a purchase order.
    SupplierDate {
        purchase_order: Paper,
        day: Date,
        reference: Option<String>,
    },
    /// The draft of an article's bill of materials.
    BillOfMaterials {
        of: String,
        lines: Vec<Wanted>,
        /// The assemblies in it that get their own draft with it.
        assemblies: Vec<(String, Vec<Wanted>)>,
    },
    /// Several new Articles, confirmed as one.
    NewArticles(Vec<Listed>),
    /// A new customer or supplier.
    Partner {
        role: Role,
        name: Option<String>,
        contact: Option<String>,
        /// As Master Data keeps it: street, postal_code, city and country.
        address: Option<Value>,
        attached: Option<Attached>,
    },
    /// A quotation with the lines of an earlier one, at today's prices.
    Like(Like),
    /// A quotation for the customer inquiry in a file.
    Inquiry(Attached),
    /// A purchase order for stock with the lines of a supplier's offer in a file.
    Offer(Attached),
    /// "Tagge die Servoantriebe mit #Antrieb": Articles, or partners of a role.
    Tagging {
        role: Option<Role>,
        subject: Subject,
        tag: String,
    },
    /// New article classes with their attributes, as Master Data takes them.
    ArticleClasses(Value),
    /// "Our address changed to Beispielweg 5, 70173 Stuttgart".
    CompanyAddress(Address),
    /// "Servicefall PK-2026-0007: Förderband bleibt stehen".
    ServiceCase(Reported),
    WorkingTime(working_time::Said),
    PartnerNote(partner_note::Said),
    /// "Use this logo", with the picture the person attached.
    CompanyLogo(Option<Attached>),
}

impl Command {
    pub(super) fn kind(&self) -> Kind {
        match self {
            Self::Quotation { .. } => Kind::SalesQuotation,
            Self::Order { .. } => Kind::SalesOrder,
            Self::Conversion(_) => Kind::SalesOrderFromQuotation,
            Self::PurchaseDrafts(_) => Kind::PurchaseOrderDrafts,
            Self::Receipt { .. } => Kind::GoodsReceipt,
            Self::Shipment(_) => Kind::Shipment,
            Self::Import(_) | Self::NewArticles(_) => Kind::MasterDataImport,
            Self::StockCorrection { .. } => Kind::StockCorrection,
            Self::StockImport(_) => Kind::StockImport,
            Self::Remainder { .. } => Kind::OrderRemainderCancellation,
            Self::DeliveryDate(_) => Kind::OrderDeliveryDate,
            Self::Reorder => Kind::ReorderPurchaseOrders,
            Self::StockPurchase { .. } | Self::Offer(_) => Kind::StockPurchaseOrder,
            Self::QuotationMail(_) => Kind::QuotationMail,
            Self::OrderMail(_) => Kind::SalesOrderMail,
            Self::InvoiceMail(_) => Kind::InvoiceMail,
            Self::PurchaseOrderMail(_) => Kind::PurchaseOrderMail,
            Self::Assembly(_) => Kind::AssemblyOrder,
            Self::AssemblyCompletion(_) => Kind::AssemblyCompletion,
            Self::Article { .. } | Self::NewArticle { .. } => Kind::ArticleRegistration,
            Self::QuotationIssue { .. } => Kind::QuotationIssue,
            Self::QuotationDecision { .. } => Kind::QuotationDecision,
            Self::PurchaseOrderIssue(_) => Kind::PurchaseOrderIssue,
            Self::SupplierDate { .. } => Kind::SupplierConfirmation,
            Self::BillOfMaterials { .. } => Kind::BillOfMaterials,
            Self::Partner { .. } => Kind::PartnerRegistration,
            Self::Like(_) | Self::Inquiry(_) => Kind::SalesQuotation,
            Self::Tagging { .. } => Kind::RecordTagging,
            Self::ArticleClasses(_) => Kind::ArticleClasses,
            Self::ServiceCase(_) => Kind::ServiceCase,
            Self::WorkingTime(_) => Kind::WorkingTime,
            Self::PartnerNote(_) => Kind::PartnerNote,
            Self::CompanyAddress(_) | Self::CompanyLogo(_) => Kind::CompanyProfile,
        }
    }
}

/// A command with one exact meaning, recognized without a model.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::workspace) struct Recognized {
    command: Command,
    language: Language,
}

impl Recognized {
    /// Prepare in the person's language, whatever the words of the request looked like.
    pub(in crate::workspace) fn in_language(mut self, language: Language) -> Self {
        self.language = language;
        self
    }

    /// Whether the operator configured every owner the command needs.
    pub(in crate::workspace) fn served(&self, owners: &Owners) -> bool {
        self.command.kind().served(owners)
    }

    /// A quotation draft for a known customer with articles by SKU, as read from a mail.
    pub(super) fn quotation(customer: Uuid, lines: Vec<(u32, String)>, language: Language) -> Self {
        Self {
            command: Command::Quotation {
                customer: Party::Id(customer),
                lines: lines
                    .into_iter()
                    .map(|(quantity, sku)| Wanted::new(quantity, Item::Text(sku)))
                    .collect(),
            },
            language,
        }
    }

    /// The draft of an order, as read from a mail.
    pub(super) fn order(customer: Uuid, lines: Vec<(u32, String)>, language: Language) -> Self {
        let mut recognized = Self::quotation(customer, lines, language);
        if let Command::Quotation { customer, lines } = recognized.command {
            recognized.command = Command::Order { customer, lines };
        }
        recognized
    }

    /// Whether it registers a new Article or partner, which a file can add facts to.
    pub(in crate::workspace) fn registers(&self) -> bool {
        matches!(
            self.command,
            Command::Article { .. } | Command::Partner { .. }
        )
    }

    /// The file that names the articles to register, when the person's words name none.
    pub(in crate::workspace) fn names_articles(&self) -> Option<&Attached> {
        match &self.command {
            Command::Article {
                sku: None,
                name: None,
                attached: Some(attached),
            } if !attached.text.trim().is_empty() => Some(attached),
            _ => None,
        }
    }

    /// The articles the model found in that file.
    pub(in crate::workspace) fn with_articles(mut self, found: Vec<ArticleFacts>) -> Self {
        if let Command::Article {
            attached: Some(attached),
            ..
        } = &mut self.command
        {
            attached.articles = Some(found);
        }
        self
    }

    /// A new record from the text of a file the person attached.
    pub(in crate::workspace) fn attached(question: &str, attached: Attached) -> Self {
        let (command, language) = register::from_attached(question, attached);
        Self { command, language }
    }

    /// The order from an accepted quotation.
    pub(super) fn conversion(number: String, language: Language) -> Self {
        Self {
            command: Command::Conversion(number),
            language,
        }
    }
}

/// A business number as people say it: `SQ-00000012`, `SQ-12`, `12` or `#12`.
/// `P0-12` is `PO-12` misread.
pub(super) fn number(text: &str, prefix: &str) -> Option<String> {
    let text = text.trim().trim_start_matches('#').to_ascii_uppercase();
    let misread = prefix.replace('O', "0");
    let digits = text
        .strip_prefix(prefix)
        .or_else(|| text.strip_prefix(&misread))
        .unwrap_or(&text);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let short = digits.len() <= 8 && digits.bytes().any(|b| b != b'0');
    (short || (9..=19).contains(&digits.len()) && !digits.starts_with('0'))
        .then(|| format!("{prefix}{digits:0>8}"))
}

pub(super) fn quotation_number(text: &str) -> Option<String> {
    number(text, "SQ-")
}

pub(super) fn purchase_order_number(text: &str) -> Option<String> {
    number(text, "PO-")
}

pub(super) fn invoice_number(text: &str) -> Option<String> {
    number(text, "INV-")
}

pub(super) fn assembly_number(text: &str) -> Option<String> {
    number(text, "AO-")
}

pub(super) type Shape = (&'static str, &'static str, Language);

const CONVERSION: &[Shape] = &[
    ("convert quotation ", " into an order", Language::English),
    (
        "convert quotation ",
        " into a sales order",
        Language::English,
    ),
    ("convert quotation ", " to an order", Language::English),
    ("convert quotation ", "", Language::English),
    ("turn quotation ", " into an order", Language::English),
    ("create an order from quotation ", "", Language::English),
    (
        "create a sales order from quotation ",
        "",
        Language::English,
    ),
    ("create order from quotation ", "", Language::English),
    ("order from quotation ", "", Language::English),
    ("wandle angebot ", " in einen auftrag um", Language::German),
    ("erstelle einen auftrag aus angebot ", "", Language::German),
    ("erstelle auftrag aus angebot ", "", Language::German),
    ("auftrag aus angebot ", "", Language::German),
];

const PURCHASE_DRAFTS: &[Shape] = &[
    ("order the missing parts for order ", "", Language::English),
    ("order the missing parts of order ", "", Language::English),
    ("order missing parts for order ", "", Language::English),
    ("buy the missing parts for order ", "", Language::English),
    ("buy the missing parts of order ", "", Language::English),
    (
        "create purchase orders for the missing parts of order ",
        "",
        Language::English,
    ),
    ("create purchase orders for order ", "", Language::English),
    (
        "bestelle die fehlenden teile für auftrag ",
        "",
        Language::German,
    ),
    ("bestelle fehlende teile für auftrag ", "", Language::German),
    (
        "fehlende teile für auftrag ",
        " bestellen",
        Language::German,
    ),
    ("bestelle fehlteile für auftrag ", "", Language::German),
    ("bestelle die fehlteile für auftrag ", "", Language::German),
    ("fehlteile für auftrag ", " bestellen", Language::German),
    ("order missing parts of order ", "", Language::English),
    ("order missing parts order ", "", Language::English),
];

const RECEIPT: &[Shape] = &[
    ("receive purchase order ", "", Language::English),
    (
        "book the goods receipt for purchase order ",
        "",
        Language::English,
    ),
    (
        "book goods receipt for purchase order ",
        "",
        Language::English,
    ),
    (
        "post the goods receipt for purchase order ",
        "",
        Language::English,
    ),
    (
        "post goods receipt for purchase order ",
        "",
        Language::English,
    ),
    ("goods receipt for purchase order ", "", Language::English),
    (
        "buche den wareneingang für bestellung ",
        "",
        Language::German,
    ),
    ("buche wareneingang für bestellung ", "", Language::German),
    ("wareneingang für bestellung ", " buchen", Language::German),
    ("wareneingang für bestellung ", "", Language::German),
    ("book the goods receipt for ", "", Language::English),
    ("book goods receipt for ", "", Language::English),
    ("goods receipt for ", "", Language::English),
    ("goods receipt ", "", Language::English),
    (
        "buche den wareneingang zu bestellung ",
        "",
        Language::German,
    ),
    ("buche den wareneingang für ", "", Language::German),
    ("buche den wareneingang zu ", "", Language::German),
    ("buche wareneingang für ", "", Language::German),
    ("buche wareneingang zu ", "", Language::German),
    ("wareneingang zu bestellung ", " buchen", Language::German),
    ("wareneingang zu bestellung ", "", Language::German),
    ("wareneingang für ", " buchen", Language::German),
    ("wareneingang für ", "", Language::German),
    ("wareneingang zu ", " buchen", Language::German),
    ("wareneingang zu ", "", Language::German),
    ("wareneingang ", " buchen", Language::German),
    ("wareneingang ", "", Language::German),
];

const SHIPMENT: &[Shape] = &[
    ("ship order ", "", Language::English),
    ("ship sales order ", "", Language::English),
    ("ship what is ready for order ", "", Language::English),
    ("create a shipment for order ", "", Language::English),
    ("book the shipment for order ", "", Language::English),
    ("liefere auftrag ", " aus", Language::German),
    ("versende auftrag ", "", Language::German),
    ("lieferung für auftrag ", " buchen", Language::German),
    ("auftrag ", " versenden", Language::German),
    ("auftrag ", " ausliefern", Language::German),
];

const ASSEMBLY: &[Shape] = &[
    ("create assembly for order ", "", Language::English),
    ("create an assembly for order ", "", Language::English),
    ("create an assembly order for order ", "", Language::English),
    ("create assembly order for order ", "", Language::English),
    ("assemble order ", "", Language::English),
    ("montage für auftrag ", " anlegen", Language::German),
    ("montageauftrag für auftrag ", " anlegen", Language::German),
    ("lege montage für auftrag ", " an", Language::German),
    ("lege montageauftrag für auftrag ", " an", Language::German),
    ("montage für auftrag ", "", Language::German),
];

const ASSEMBLY_COMPLETION: &[Shape] = &[
    ("complete assembly ", "", Language::English),
    ("complete assembly order ", "", Language::English),
    ("finish assembly ", "", Language::English),
    ("report assembly ", " as finished", Language::English),
    ("assembly ", " is finished", Language::English),
    ("assembly ", " finished", Language::English),
    ("montage ", " fertigmelden", Language::German),
    ("montage ", " fertig melden", Language::German),
    ("montage ", " ist fertig", Language::German),
    ("montageauftrag ", " fertigmelden", Language::German),
    ("melde montage ", " fertig", Language::German),
];

const REMAINDER: &[Shape] = &[
    (
        "the customer no longer wants the rest of order ",
        "",
        Language::English,
    ),
    (
        "customer no longer wants the rest of order ",
        "",
        Language::English,
    ),
    (
        "the customer does not want the rest of order ",
        "",
        Language::English,
    ),
    ("cancel the rest of order ", "", Language::English),
    ("cancel the open rest of order ", "", Language::English),
    ("cancel the remainder of order ", "", Language::English),
    ("cancel what is still open of order ", "", Language::English),
    (
        "der kunde will den rest von auftrag ",
        " nicht mehr",
        Language::German,
    ),
    (
        "der kunde möchte den rest von auftrag ",
        " nicht mehr",
        Language::German,
    ),
    ("storniere den rest von auftrag ", "", Language::German),
    (
        "storniere den offenen rest von auftrag ",
        "",
        Language::German,
    ),
    ("storniere die restmenge von auftrag ", "", Language::German),
];

/// Sales keeps a reduction reason of up to this many characters.
const MAX_REMAINDER_REASON_CHARS: usize = 500;

const QUOTATION: &[(&str, Language)] = &[
    ("create a quotation for ", Language::English),
    ("create a quote for ", Language::English),
    ("create quotation for ", Language::English),
    ("prepare a quotation for ", Language::English),
    ("make a quotation for ", Language::English),
    ("draft a quotation for ", Language::English),
    ("new quotation for ", Language::English),
    ("quotation for ", Language::English),
    ("erstelle ein angebot für ", Language::German),
    ("erstelle angebot für ", Language::German),
    ("neues angebot für ", Language::German),
    ("angebot für ", Language::German),
    // "Quotation customer K: 2× M", "Angebot Kunde K: 2× M".
    ("quotation ", Language::English),
    ("angebot ", Language::German),
];

/// The single number token of a shape such as "ship order 42".
fn shaped<'a>(lower: &'a str, shapes: &[Shape]) -> Option<(&'a str, Language)> {
    shapes.iter().find_map(|(prefix, suffix, language)| {
        let rest = lower.strip_prefix(prefix)?.strip_suffix(suffix)?.trim();
        let rest = rest.strip_prefix("nr. ").unwrap_or(rest);
        (!rest.is_empty() && !rest.contains(' ')).then_some((rest, *language))
    })
}

fn plain(text: &str) -> Option<String> {
    let text = text.trim().trim_end_matches('.');
    let text = text
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(text)
        .trim();
    (!text.is_empty()
        && text.chars().count() <= MAX_NAME_CHARS
        && !text
            .chars()
            .any(|c| c.is_control() || matches!(c, '"' | ';' | '?' | '!')))
    .then(|| text.to_owned())
}

/// The article without a word for pieces before it: "Stück NM-1000", "× NM-1000".
pub(super) fn without_pieces(mut item: &str) -> &str {
    for filler in [
        "x ",
        "× ",
        "pcs ",
        "pieces of ",
        "pieces ",
        "piece ",
        "ea ",
        "units ",
        "stück ",
        "stk ",
        "of ",
    ] {
        if let Some(start) = item.get(..filler.len())
            && start.to_lowercase() == filler
        {
            item = item[filler.len()..].trim_start();
        }
    }
    item
}

/// `2 NM-1000`, `2x "Motor 24V"`, `2 pieces of machine`.
fn wanted(text: &str) -> Option<Wanted> {
    let text = text.trim();
    let (count, rest) = text.split_once(char::is_whitespace)?;
    let count = count.strip_suffix(['x', 'X', '×']).unwrap_or(count);
    let quantity: u32 = count.parse().ok()?;
    if !(1..=MAX_QUANTITY).contains(&quantity) || quantity.to_string() != count {
        return None;
    }
    plain(without_pieces(rest.trim_start())).map(|item| Wanted::new(quantity, Item::Text(item)))
}

fn lines(text: &str) -> Option<Vec<Wanted>> {
    let mut parts = vec![text.to_owned()];
    for separator in [", ", " and ", " und ", " & "] {
        parts = parts
            .iter()
            .flat_map(|part| part.split(separator).map(str::to_owned))
            .collect();
    }
    let lines: Vec<Wanted> = parts
        .iter()
        .map(|part| wanted(part))
        .collect::<Option<_>>()?;
    (1..=MAX_LINES).contains(&lines.len()).then_some(lines)
}

const CUSTOMER_AFTER: &[&str] = &[
    " for customer ",
    " for the customer ",
    " für kunde ",
    " für kunden ",
    " für den kunden ",
];
const CUSTOMER_FIRST: &[&str] = &[
    "customer ",
    "the customer ",
    "kunde ",
    "kunden ",
    "den kunden ",
];
const ITEMS_AFTER: &[&str] = &[": ", " with ", " mit "];

fn quotation(original: &str, lower: &str) -> Option<Recognized> {
    let (prefix, language) = QUOTATION
        .iter()
        .find(|(prefix, _)| lower.starts_with(prefix))?;
    let (rest, rest_lower) = (&original[prefix.len()..], &lower[prefix.len()..]);
    let (customer, items) = if let Some(marker) = CUSTOMER_FIRST
        .iter()
        .find(|marker| rest_lower.starts_with(**marker))
    {
        let (rest, rest_lower) = (&rest[marker.len()..], &rest_lower[marker.len()..]);
        let at = ITEMS_AFTER
            .iter()
            .filter_map(|separator| {
                rest_lower
                    .find(separator)
                    .map(|index| (index, separator.len()))
            })
            .min()?;
        (&rest[..at.0], &rest[at.0 + at.1..])
    } else if let Some((index, length)) = CUSTOMER_AFTER
        .iter()
        .filter_map(|marker| rest_lower.rfind(marker).map(|index| (index, marker.len())))
        .max()
    {
        (&rest[index + length..], &rest[..index])
    } else {
        // "Angebot für Müller GmbH: 2× NM-1000"
        rest.split_once(": ")?
    };
    Some(Recognized {
        command: Command::Quotation {
            customer: Party::Name(plain(customer)?),
            lines: lines(items)?,
        },
        language: *language,
    })
}

/// Applying the spreadsheet import the person selected, whatever the words asked.
pub(in crate::workspace) fn import(id: Uuid, text: &str) -> Recognized {
    Recognized {
        command: Command::Import(id),
        language: Language::guess(text),
    }
}

/// Applying the stock spreadsheet the person selected, whatever the words asked.
pub(in crate::workspace) fn stock_import(id: Uuid, text: &str) -> Recognized {
    Recognized {
        command: Command::StockImport(id),
        language: Language::guess(text),
    }
}

/// Bound on a counted quantity, as Inventory accepts it.
const MAX_COUNTED: u32 = 1_000_000;
/// Inventory keeps a correction reason of up to this many characters.
const MAX_REASON_CHARS: usize = 200;

/// Sentences that state how many pieces of an article are really there. `{n}` is the count,
/// `{item}` the article (SKU or name).
const COUNTS: &[(&str, Language)] = &[
    ("we only have {n} of {item} left", Language::English),
    ("we only have {n} {item} left", Language::English),
    ("we have only {n} of {item} left", Language::English),
    ("we have only {n} {item} left", Language::English),
    ("there are only {n} of {item} left", Language::English),
    ("there are only {n} {item} left", Language::English),
    ("only {n} of {item} left", Language::English),
    ("only {n} {item} left", Language::English),
    ("we counted {n} of {item}", Language::English),
    ("we counted {n} {item}", Language::English),
    ("set the stock of {item} to {n}", Language::English),
    ("set stock of {item} to {n}", Language::English),
    ("set the opening stock of {item} to {n}", Language::English),
    ("set opening stock of {item} to {n}", Language::English),
    ("opening stock of {item} is {n}", Language::English),
    ("wir haben nur noch {n} von {item}", Language::German),
    ("wir haben nur noch {n} {item}", Language::German),
    ("es sind nur noch {n} von {item} da", Language::German),
    ("es sind nur noch {n} {item} da", Language::German),
    ("nur noch {n} von {item} übrig", Language::German),
    ("nur noch {n} {item} übrig", Language::German),
    ("wir haben {n} von {item} gezählt", Language::German),
    ("wir haben {n} {item} gezählt", Language::German),
    ("setze den bestand von {item} auf {n}", Language::German),
    ("setze bestand von {item} auf {n}", Language::German),
    ("bestand von {item} auf {n} setzen", Language::German),
    (
        "setze den anfangsbestand von {item} auf {n}",
        Language::German,
    ),
    ("anfangsbestand von {item} auf {n} setzen", Language::German),
    ("anfangsbestand von {item} ist {n}", Language::German),
];

/// The count and the article text of one sentence shape, in the original spelling.
fn counted_in<'a>(original: &'a str, lower: &str, shape: &str) -> Option<(u32, &'a str)> {
    let (before_n, after_n) = shape.split_once("{n}")?;
    let (count, item) = if let Some((middle, rest)) = after_n.split_once("{item}") {
        // "{n} … {item}": the count is the word right after the prefix.
        let body = lower.strip_prefix(before_n)?.strip_suffix(rest)?;
        let start = before_n.len();
        let split = body.find(middle)?;
        (
            &original[start..start + split],
            &original[start + split + middle.len()..start + body.len()],
        )
    } else {
        // "{item} … {n}": the count is the last word.
        let (prefix, middle) = before_n.split_once("{item}")?;
        let body = lower.strip_prefix(prefix)?.strip_suffix(after_n)?;
        let split = body.rfind(middle)?;
        let start = prefix.len();
        (
            &original[start + split + middle.len()..start + body.len()],
            &original[start..start + split],
        )
    };
    let counted: u32 = count.parse().ok()?;
    (counted <= MAX_COUNTED && counted.to_string() == count).then_some((counted, item))
}

fn stock_count(original: &str, lower: &str) -> Option<Recognized> {
    COUNTS.iter().find_map(|(shape, language)| {
        let (counted, item) = counted_in(original, lower, shape)?;
        let mut item = item.trim();
        for filler in [
            "article ",
            "artikel ",
            "pieces of ",
            "pcs of ",
            "pcs ",
            "stück ",
            "stk ",
            "x ",
        ] {
            if item.to_lowercase().starts_with(filler) {
                item = item[filler.len()..].trim_start();
            }
        }
        let reason: String = original.chars().take(MAX_REASON_CHARS).collect();
        Some(Recognized {
            command: Command::StockCorrection {
                item: Item::Text(plain(item)?),
                counted,
                reason,
            },
            language: *language,
        })
    })
}

/// Recognize the exact command shapes. Everything else keeps its existing routing.
pub(in crate::workspace) fn recognize(text: &str) -> Option<Recognized> {
    let trimmed = text.trim().trim_end_matches(['?', '.', '!']).trim_end();
    let original = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = original.to_lowercase();
    // Byte offsets in the lower-case text must hold in the original spelling.
    if lower.len() != original.len() {
        return None;
    }
    let simple = [
        (CONVERSION, quotation_number as fn(&str) -> Option<String>),
        (PURCHASE_DRAFTS, order_number),
        (RECEIPT, purchase_order_number),
        (SHIPMENT, order_number),
    ];
    for (index, (shapes, normalize)) in simple.into_iter().enumerate() {
        if let Some((token, language)) = shaped(&lower, shapes) {
            let number = normalize(token)?;
            let command = match index {
                0 => Command::Conversion(number),
                1 => Command::PurchaseDrafts(number),
                2 => Command::Receipt {
                    number,
                    lines: Vec::new(),
                },
                _ => Command::Shipment(number),
            };
            return Some(Recognized { command, language });
        }
    }
    if let Some((token, language)) = shaped(&lower, ASSEMBLY) {
        let command = Command::Assembly(order_number(token)?);
        return Some(Recognized { command, language });
    }
    if let Some((token, language)) = shaped(&lower, ASSEMBLY_COMPLETION) {
        let command = Command::AssemblyCompletion(assembly_number(token)?);
        return Some(Recognized { command, language });
    }
    if let Some((token, language)) = shaped(&lower, mail::PURCHASE_SHAPES) {
        let command = Command::PurchaseOrderMail(purchase_order_number(token)?);
        return Some(Recognized { command, language });
    }
    if let Some((token, language)) = shaped(&lower, mail::ORDER_SHAPES) {
        let command = Command::OrderMail(order_number(token)?);
        return Some(Recognized { command, language });
    }
    if let Some((token, language)) = shaped(&lower, mail::INVOICE_SHAPES) {
        let command = Command::InvoiceMail(invoice_number(token)?);
        return Some(Recognized { command, language });
    }
    if let Some((token, language)) = shaped(&lower, mail::SHAPES) {
        let command = Command::QuotationMail(quotation_number(token)?);
        return Some(Recognized { command, language });
    }
    if let Some((token, language)) = shaped(&lower, delivery::ORDER) {
        let command = Command::DeliveryDate(order_number(token)?);
        return Some(Recognized { command, language });
    }
    if let Some((token, language)) = shaped(&lower, REMAINDER) {
        let number = order_number(token)?;
        let reason = original.chars().take(MAX_REMAINDER_REASON_CHARS).collect();
        let command = Command::Remainder { number, reason };
        return Some(Recognized { command, language });
    }
    if let Some(language) = stock::reorder_command(&lower) {
        let command = Command::Reorder;
        return Some(Recognized { command, language });
    }
    stock_count(&original, &lower)
        .or_else(|| {
            register::recognize(&original, &lower)
                .or_else(|| tagging::recognize(&original, &lower))
                .or_else(|| company::recognize(&original, &lower))
                .or_else(|| service_case::recognize(&original, &lower))
                .or_else(|| working_time::recognize(&original, &lower))
                .map(|(command, language)| Recognized { command, language })
        })
        .or_else(|| quotation(&original, &lower))
        .or_else(|| stock_purchase(&original, &lower))
}

/// The fixed sentences of the Goal 1 commands, in German and English: what a person can
/// say to have them prepared without a model.
const FORMS: &[(Kind, &str, &str)] = &[
    (
        Kind::SalesQuotation,
        "Angebot Kunde Beispiel GmbH: 2× NM-1000",
        "Quotation customer Example Ltd: 2× NM-1000",
    ),
    (
        Kind::SalesOrderFromQuotation,
        "Auftrag aus Angebot SQ-00000012",
        "Order from quotation SQ-00000012",
    ),
    (
        Kind::PurchaseOrderDrafts,
        "Fehlteile für Auftrag 42 bestellen",
        "Order missing parts for order 42",
    ),
    (
        Kind::GoodsReceipt,
        "Wareneingang PO-00000007",
        "Goods receipt PO-00000007",
    ),
    (Kind::Shipment, "Auftrag 42 versenden", "Ship order 42"),
    (
        Kind::AssemblyOrder,
        "Montage für Auftrag 42 anlegen",
        "Create assembly for order 42",
    ),
    (
        Kind::AssemblyCompletion,
        "Montage 7 fertigmelden",
        "Complete assembly 7",
    ),
    (
        Kind::ServiceCase,
        "Servicefall PK-2026-0007: Förderband bleibt stehen",
        "Service case PK-2026-0007: Conveyor stops",
    ),
];

/// The fixed command sentences this person may use, in their language: the help when no
/// model is there to understand free phrasing.
pub(in crate::workspace) fn forms(
    granted: &[Catalog],
    owners: &Owners,
    language: Language,
) -> Vec<&'static str> {
    FORMS
        .iter()
        .filter(|(kind, _, _)| granted.contains(&kind.catalog()) && kind.served(owners))
        .map(|(_, german, english)| match language {
            Language::German => *german,
            Language::English => *english,
        })
        .collect()
}

const STOCK_PURCHASE: &[(&str, &str, Language)] = &[
    ("order ", " from ", Language::English),
    ("buy ", " from ", Language::English),
    ("bestelle ", " bei ", Language::German),
    ("kaufe ", " bei ", Language::German),
];

/// "Order 5 of NM-1000 from SUP-A", "Bestelle 5 NM-1000 und 2 NM-2000 bei SUP-A".
fn stock_purchase(original: &str, lower: &str) -> Option<Recognized> {
    STOCK_PURCHASE
        .iter()
        .find_map(|(prefix, marker, language)| {
            let rest_lower = lower.strip_prefix(prefix)?;
            let at = prefix.len() + rest_lower.rfind(marker)?;
            let items = &original[prefix.len()..at];
            let supplier = plain(&original[at + marker.len()..])?;
            Some(Recognized {
                command: Command::StockPurchase {
                    supplier,
                    lines: lines(items)?,
                },
                language: *language,
            })
        })
}

/// A command that names one record by its number, a service case or working time.
pub(super) fn validate(
    kind: Kind,
    arguments: &Map<String, Value>,
) -> Result<Command, InvalidArguments> {
    let only = |key: &str| {
        (arguments.len() == 1 && arguments.contains_key(key))
            .then_some(())
            .ok_or(InvalidArguments)
    };
    let number_of = |key: &str, normalize: fn(&str) -> Option<String>| {
        only(key)?;
        arguments
            .get(key)
            .and_then(Value::as_str)
            .and_then(normalize)
            .ok_or(InvalidArguments)
    };
    Ok(match kind {
        Kind::SalesOrderFromQuotation => {
            Command::Conversion(number_of("quotation_number", quotation_number)?)
        }
        Kind::PurchaseOrderDrafts => {
            Command::PurchaseDrafts(number_of("order_number", order_number)?)
        }
        Kind::Shipment => Command::Shipment(number_of("order_number", order_number)?),
        Kind::QuotationMail => {
            Command::QuotationMail(number_of("quotation_number", quotation_number)?)
        }
        Kind::SalesOrderMail => Command::OrderMail(number_of("order_number", order_number)?),
        Kind::InvoiceMail => Command::InvoiceMail(number_of("invoice_number", invoice_number)?),
        Kind::PurchaseOrderMail => {
            Command::PurchaseOrderMail(number_of("purchase_order_number", purchase_order_number)?)
        }
        Kind::ServiceCase => Command::ServiceCase(service_case::validate(arguments)?),
        Kind::WorkingTime => Command::WorkingTime(working_time::validate(arguments)?),
        Kind::PartnerNote => Command::PartnerNote(partner_note::validate(arguments)?),
        Kind::SalesQuotation
        | Kind::SalesOrder
        | Kind::AddUser
        | Kind::SetUserRoles
        | Kind::SupplierConfirmation
        | Kind::MasterDataImport
        | Kind::StockCorrection
        | Kind::StockImport
        | Kind::OrderRemainderCancellation
        | Kind::OrderDeliveryDate
        | Kind::ReorderPurchaseOrders
        | Kind::StockPurchaseOrder
        | Kind::AssemblyOrder
        | Kind::AssemblyCompletion
        | Kind::ArticleRegistration
        | Kind::PartnerRegistration
        | Kind::RecordTagging
        | Kind::ArticleClasses
        | Kind::CompanyProfile
        | Kind::GoodsReceipt
        | Kind::QuotationIssue
        | Kind::QuotationDecision
        | Kind::PurchaseOrderIssue
        | Kind::BillOfMaterials => {
            return Err(InvalidArguments);
        }
    })
}

/// Prepare a recognized command for the caller.
pub(in crate::workspace) async fn prepare_recognized(
    recognized: Recognized,
    run: &mut Run<'_>,
) -> Result<(), StatusCode> {
    run.language = recognized.language;
    prepare(recognized.command, run).await
}

/// Read what the command needs and, when it can be done, leave its request in `run.prepared`.
/// Missing permissions, unknown or ambiguous names and records in the wrong state are
/// explained in the answer instead.
pub(super) async fn prepare(command: Command, run: &mut Run<'_>) -> Result<(), StatusCode> {
    let kind = command.kind();
    // Who may read the date but not change the order still gets the date, without a proposal.
    if let Command::DeliveryDate(number) = &command
        && !run.granted.contains(&kind.catalog())
        && run.granted.contains(&Catalog::DeliveryDate)
        && run.granted.contains(&Catalog::SalesOrder)
    {
        return delivery::prepare_order(run, number, false).await;
    }
    if !run.granted.contains(&kind.catalog()) {
        let missing: Vec<&'static str> = kind
            .catalog()
            .permissions()
            .iter()
            .copied()
            .filter(|permission| run.denied.contains(permission))
            .collect();
        let list = missing.join(", ");
        let (english, german) = kind.action();
        run.say(
            format!("You may not {english}; you are missing {list}."),
            format!("Du darfst keine {german}; es fehlt {list}."),
        );
        run.missing_permissions = missing;
        return Ok(());
    }
    match command {
        Command::Quotation { customer, lines } => prepare_quotation(run, customer, lines).await,
        Command::Order { customer, lines } => {
            prepare_offer(run, customer, lines, Kind::SalesOrder).await
        }
        Command::Conversion(number) => prepare_conversion(run, &number).await,
        Command::PurchaseDrafts(number) => prepare_purchase_drafts(run, &number).await,
        Command::Receipt { number, lines } => prepare_receipt(run, &number, lines).await,
        Command::NewArticle { sku, name, facts } => {
            register::prepare_stated(run, sku, name, *facts).await
        }
        Command::QuotationIssue { quotation, until } => {
            papers::issue_quotation(run, &quotation, until).await
        }
        Command::QuotationDecision {
            quotation,
            accepted,
        } => papers::decide(run, &quotation, accepted).await,
        Command::PurchaseOrderIssue(paper) => papers::issue_purchase_order(run, &paper).await,
        Command::SupplierDate {
            purchase_order,
            day,
            reference,
        } => confirmation::prepare_date(run, &purchase_order, day, reference).await,
        Command::BillOfMaterials {
            of,
            lines,
            assemblies,
        } => parts_list::prepare(run, of, lines, assemblies).await,
        Command::Shipment(number) => prepare_shipment(run, &number).await,
        Command::Import(id) => prepare_import(run, id).await,
        Command::NewArticles(articles) => article_list::prepare(run, articles, None).await,
        Command::StockCorrection {
            item,
            counted,
            reason,
        } => prepare_stock_correction(run, item, counted, reason).await,
        Command::StockImport(id) => prepare_stock_import(run, id).await,
        Command::Remainder { number, reason } => prepare_remainder(run, &number, reason).await,
        Command::DeliveryDate(number) => delivery::prepare_order(run, &number, true).await,
        Command::Reorder => stock::prepare_reorder(run).await,
        Command::StockPurchase { supplier, lines } => {
            prepare_stock_purchase(run, supplier, lines).await
        }
        Command::QuotationMail(number) => mail::prepare(run, &number).await,
        Command::OrderMail(number) => mail::prepare_order(run, &number).await,
        Command::InvoiceMail(number) => mail::prepare_invoice(run, &number).await,
        Command::PurchaseOrderMail(number) => mail::prepare_purchase_order(run, &number).await,
        Command::Assembly(number) => assembly::prepare_order(run, &number).await,
        Command::AssemblyCompletion(number) => assembly::prepare_completion(run, &number).await,
        Command::Article {
            sku,
            name,
            attached,
        } => register::prepare_article(run, sku, name, attached).await,
        Command::Partner {
            role,
            name,
            contact,
            address,
            attached,
        } => register::prepare_partner(run, role, name, contact, address, attached).await,
        Command::Like(like) => register::prepare_like(run, like).await,
        Command::Inquiry(attached) => register::prepare_inquiry(run, &attached).await,
        Command::Offer(attached) => offer::prepare(run, attached).await,
        Command::Tagging { role, subject, tag } => tagging::prepare(run, role, subject, tag).await,
        Command::ArticleClasses(classes) => article_classes::prepare(run, classes).await,
        Command::CompanyAddress(address) => company::prepare(run, address).await,
        Command::ServiceCase(reported) => service_case::prepare(run, reported).await,
        Command::WorkingTime(said) => working_time::prepare(run, said).await,
        Command::PartnerNote(said) => partner_note::prepare(run, said).await,
        Command::CompanyLogo(attached) => company::prepare_logo(run, attached).await,
    }
}

fn canonical(value: &Value) -> Option<Uuid> {
    let text = value.as_str()?;
    Uuid::try_parse(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
}

fn money(value: &Value) -> Option<Money> {
    Money::parse(text(&value["amount"])?, text(&value["currency"])?).ok()
}

fn shown(value: &Value, language: Language) -> String {
    money(value).map_or_else(|| "?".to_owned(), |money| amount::of(&money, language))
}

fn count(value: u32) -> Value {
    json!({"value": value.to_string(), "unit": "EA"})
}

/// The one record `wanted` names among `matches`: an exact code or name, or the only match.
pub(super) fn pick<'a>(matches: &'a [Value], wanted: &str, code: &str) -> Option<&'a Value> {
    let exact = |key: &str| {
        let mut found = matches.iter().filter(|row| {
            text(&row[key]).is_some_and(|value| value.to_lowercase() == wanted.to_lowercase())
        });
        let first = found.next()?;
        found.next().is_none().then_some(first)
    };
    exact(code)
        .or_else(|| exact("name"))
        .or_else(|| (matches.len() == 1).then(|| &matches[0]))
}

/// A search names the record by its plain `id`.
fn record_id(row: &Value, key: &str) -> Option<Uuid> {
    canonical(&row[key]).or_else(|| canonical(&row["id"]))
}

/// The one article whose number differs only in its separators: `NM1000` for `NM-1000`.
async fn same_number(run: &mut Run<'_>, wanted: &str) -> Result<Option<Value>, StatusCode> {
    let compact = |sku: &str| sku.replace('-', "");
    let (_, found) = run
        .read(Tool::ArticleSearch, json!({"query": wanted}))
        .await?;
    let mut same = (found["matches"].as_array().into_iter().flatten())
        .filter(|row| text(&row["sku"]).is_some_and(|sku| compact(sku) == compact(wanted)));
    Ok(same.next().filter(|_| same.next().is_none()).cloned())
}

/// Explain that `wanted` matched nothing or several records; the several become candidates.
pub(super) fn unresolved(
    run: &mut Run<'_>,
    matches: &[Value],
    wanted: &str,
    resource: &'static str,
) {
    let (code, id, english, german) = match resource {
        "partner" => ("code", "id", "customer", "Kunde"),
        _ => ("sku", "article_id", "article", "Artikel"),
    };
    if matches.is_empty() {
        run.say(
            format!("No {english} matches \"{wanted}\"."),
            format!("Kein {german} passt zu \"{wanted}\"."),
        );
        return;
    }
    let mut listed = Vec::new();
    for row in matches {
        let (Some(record), Some(label), Some(name)) =
            (record_id(row, id), text(&row[code]), text(&row["name"]))
        else {
            continue;
        };
        listed.push(format!("{label} ({name})"));
        run.candidates.push(Candidate {
            resource,
            id: record.to_string(),
            label: label.to_owned(),
            name: name.to_owned(),
        });
    }
    let list = listed.join(", ");
    run.say(
        format!("Several {english}s match \"{wanted}\": {list}. Ask again with the exact one."),
        format!("Mehrere passen zu \"{wanted}\": {list}. Bitte genau einen nennen."),
    );
}

/// The customer's id, code and name, or `None` after explaining why not.
async fn customer(run: &mut Run<'_>, party: Party) -> Result<Option<Value>, StatusCode> {
    partner(run, party, "customer").await
}

/// The partner in this role by name or code, or `None` after explaining why not.
pub(super) async fn partner(
    run: &mut Run<'_>,
    party: Party,
    role: &str,
) -> Result<Option<Value>, StatusCode> {
    let (english_role, german_role) = match role {
        "supplier" => ("suppliers", "Lieferanten"),
        _ => ("customers", "Kunden"),
    };
    let row = match party {
        Party::Open(_) => return Ok(None),
        Party::Name(name) => {
            let (outcome, found) = run
                .read(Tool::PartnerSearch, json!({"role": role, "query": name}))
                .await?;
            let matches = match outcome {
                Outcome::Found => found["matches"].as_array().cloned().unwrap_or_default(),
                Outcome::NoMatch => Vec::new(),
                _ => {
                    run.say(
                        format!("Master Data could not search {english_role} for \"{name}\"."),
                        format!("Master Data konnte keine {german_role} zu \"{name}\" suchen."),
                    );
                    return Ok(None);
                }
            };
            let Some(row) = pick(&matches, &name, "code") else {
                unresolved(run, &matches, &name, "partner");
                return Ok(None);
            };
            row.clone()
        }
        Party::Id(id) => {
            let (outcome, row) = run
                .read(Tool::PartnerGet, json!({"partner_id": id}))
                .await?;
            if outcome != Outcome::Found {
                run.say(
                    "That partner is not known.".to_owned(),
                    "Dieser Partner ist nicht bekannt.".to_owned(),
                );
                return Ok(None);
            }
            row
        }
    };
    let id = canonical(&row["id"])
        .or_else(|| canonical(&row["partner_id"]))
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Some(json!({
        "id": id,
        "code": text(&row["code"]).unwrap_or_default(),
        "name": text(&row["name"]).unwrap_or_default(),
    })))
}

/// The article's SKU and name, or `None` after explaining why not.
pub(super) async fn article(
    run: &mut Run<'_>,
    item: Item,
) -> Result<Option<(String, String)>, StatusCode> {
    let row = match item {
        Item::Text(wanted) => {
            let sku = (!wanted.contains(char::is_whitespace)
                && wanted.bytes().any(|b| b.is_ascii_digit()))
            .then(|| intent::sku(&wanted))
            .flatten();
            if let Some(sku) = sku {
                let (outcome, row) = run.read(Tool::ArticleBySku, json!({"sku": sku})).await?;
                let row = if outcome == Outcome::Found {
                    Some(row)
                } else {
                    same_number(run, &sku).await?
                };
                let Some(row) = row else {
                    run.say(
                        format!("There is no article with SKU {sku}."),
                        format!("Es gibt keinen Artikel mit der SKU {sku}."),
                    );
                    return Ok(None);
                };
                row
            } else {
                let (_, found) = run
                    .read(Tool::ArticleSearch, json!({"query": wanted}))
                    .await?;
                let matches = found["matches"].as_array().cloned().unwrap_or_default();
                let Some(row) = chosen(&matches, &wanted) else {
                    unresolved(run, &matches, &wanted, "article");
                    return Ok(None);
                };
                row.clone()
            }
        }
    };
    let sku = text(&row["sku"])
        .and_then(intent::sku)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Some((
        sku,
        text(&row["name"]).unwrap_or_default().to_owned(),
    )))
}

/// A price in EUR for a unit Sales sells in: pieces, hours or a flat rate.
fn sales_price(value: &Value) -> Option<UnitPrice> {
    let price: UnitPrice = serde_json::from_value(value.clone()).ok()?;
    (price.currency.as_str() == "EUR" && matches!(price.per.unit.as_str(), "EA" | "H" | "LS"))
        .then_some(price)
}

/// `EUR 12.50`, and `EUR 12.50 / 100` for a price of more than one unit.
fn shown_price(price: &UnitPrice, language: Language) -> String {
    // At least cents; a price per hundred may have more.
    let mut amount = price.amount.to_string();
    match amount.split_once('.').map(|(_, cents)| cents.len()) {
        None => amount.push_str(".00"),
        Some(1) => amount.push('0'),
        Some(_) => {}
    }
    let shown = amount::money(&amount, "EUR", language);
    match price.per.value.to_string().as_str() {
        "1" => shown,
        basis => format!("{shown} / {basis}"),
    }
}

pub(super) async fn prepare_quotation(
    run: &mut Run<'_>,
    party: Party,
    wanted: Vec<Wanted>,
) -> Result<(), StatusCode> {
    prepare_offer(run, party, wanted, Kind::SalesQuotation).await
}

/// The draft of a quotation or of an order: Sales takes the same offer for both.
async fn prepare_offer(
    run: &mut Run<'_>,
    party: Party,
    wanted: Vec<Wanted>,
    kind: Kind,
) -> Result<(), StatusCode> {
    let order = kind == Kind::SalesOrder;
    // A draft may wait for its customer when a subject says what it is about.
    let (customer, subject) = match party {
        Party::Open(subject) => (None, Some(subject)),
        party => match customer(run, party).await? {
            Some(customer) => (Some(customer), None),
            None => return Ok(()),
        },
    };
    let mut articles = Vec::with_capacity(wanted.len());
    for line in wanted {
        let Some((sku, name)) = article(run, line.item).await? else {
            return Ok(());
        };
        // Sales sells pieces, hours and flat rates; a measure is never read for a quotation.
        let Amount::Pieces(quantity) = line.quantity else {
            return Err(StatusCode::UNPROCESSABLE_ENTITY);
        };
        articles.push((quantity, sku, name));
    }
    let mut lines = Vec::new();
    let mut body_lines = Vec::new();
    let mut said = Vec::new();
    let mut said_german = Vec::new();
    let mut total: Option<Money> = None;
    let mut gross = false;
    for (quantity, sku, name) in articles {
        // The sales price Master Data keeps, as Sales reads it when it saves the draft.
        let (outcome, row) = run.read(Tool::ArticleBySku, json!({"sku": sku})).await?;
        let price = (outcome == Outcome::Found)
            .then(|| sales_price(&row["commercial"]["sales_price"]))
            .flatten();
        gross |= row["commercial"]["sales_price_includes_vat"] == true;
        let Some(price) = price else {
            run.say(
                format!("{sku} ({name}) has no sales price in EUR yet. Enter it on the article, or use the form with your own price."),
                format!("{sku} ({name}) hat noch keinen Verkaufspreis in EUR. Trag ihn am Artikel ein oder nutze das Formular mit eigenem Preis."),
            );
            return Ok(());
        };
        let ordered = Quantity::parse(&quantity.to_string(), price.per.unit.as_str())
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let net = line_net(&ordered, &price, Rounding::COMMERCIAL)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let each = |language| shown_price(&price, language);
        total = Some(match total {
            Some(total) => total
                .checked_add(&net)
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
            None => net,
        });
        let (unit_en, unit_de) = match price.per.unit.as_str() {
            "H" => ("h", "h"),
            "LS" => ("flat rate", "pauschal"),
            _ => ("EA", "Stück"),
        };
        said.push(format!(
            "{quantity} {unit_en} {sku} {name} at {} = {}",
            each(Language::English),
            amount::of(&net, Language::English)
        ));
        said_german.push(format!(
            "{quantity} {unit_de} {sku} {name} zu {} = {}",
            each(Language::German),
            amount::of(&net, Language::German)
        ));
        body_lines.push(json!({"sku": sku, "quantity": ordered}));
        lines.push(json!({
            "sku": sku, "name": name, "quantity": ordered, "unit_price": price, "net": net
        }));
    }
    let total = total.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let (who_en, who_de) = match (&customer, &subject) {
        (Some(customer), _) => {
            let who = format!(
                "{} ({})",
                text(&customer["name"]).unwrap_or_default(),
                text(&customer["code"]).unwrap_or_default()
            );
            (format!("for {who}"), format!("für {who}"))
        }
        (None, subject) => {
            let subject = subject.as_deref().unwrap_or_default();
            (
                format!("\"{subject}\" without a customer yet"),
                format!("„{subject}“ noch ohne Kunden"),
            )
        }
    };
    let (list, german_list) = (said.join("; "), said_german.join("; "));
    let with_vat = |language| {
        let note = amount::vat_note(gross, language);
        format!("{}{note}", amount::of(&total, language))
    };
    let (total_en, total_de) = (with_vat(Language::English), with_vat(Language::German));
    let (what, was) = if order {
        ("order", "Auftragsentwurf")
    } else {
        ("quotation", "Angebotsentwurf")
    };
    run.say(
        format!("Create a draft {what} {who_en}: {list}. Total {total_en} at today's catalog prices; Sales prices the draft when it saves it."),
        format!("{was} {who_de} anlegen: {german_list}. Summe {total_de} zu heutigen Katalogpreisen; Sales berechnet die Preise beim Speichern."),
    );
    let mut offer = json!({"lines": body_lines});
    let mut details = json!({"lines": lines, "total": total});
    if gross {
        details["prices_include_vat"] = json!(true);
    }
    if let Some(customer) = customer {
        offer["customer_id"] = customer["id"].clone();
        details["customer"] = customer;
    }
    if let Some(subject) = subject {
        offer["subject"] = json!(subject);
        details["subject"] = json!(subject);
    }
    run.prepared = Some(Prepared {
        kind,
        path: if order {
            "/v1/sales/orders".to_owned()
        } else {
            "/v1/sales/quotations".to_owned()
        },
        body: json!({
            "id": Uuid::new_v4(),
            "offer": offer
        }),
        summary: String::new(),
        details,
    });
    Ok(())
}

/// A purchase order for stock from the named supplier.
async fn prepare_stock_purchase(
    run: &mut Run<'_>,
    supplier: String,
    wanted: Vec<Wanted>,
) -> Result<(), StatusCode> {
    let Some(supplier) = partner(run, Party::Name(supplier), "supplier").await? else {
        return Ok(());
    };
    let mut lines = Vec::with_capacity(wanted.len());
    for line in wanted {
        let Some((sku, name)) = article(run, line.item).await? else {
            return Ok(());
        };
        lines.push(StockLine {
            quantity: line.quantity,
            sku,
            name,
            unit_price: None,
        });
    }
    propose_stock_purchase(run, supplier, lines, None);
    Ok(())
}

pub(super) struct StockLine {
    pub(super) quantity: Amount,
    pub(super) sku: String,
    pub(super) name: String,
    /// Without one, Procurement takes the article's purchase price when it saves the draft.
    pub(super) unit_price: Option<UnitPrice>,
}

/// Propose the draft; nothing is ordered until it is issued. `source` is the file it is from.
pub(super) fn propose_stock_purchase(
    run: &mut Run<'_>,
    supplier: Value,
    stock_lines: Vec<StockLine>,
    source: Option<Value>,
) {
    let mut body_lines = Vec::with_capacity(stock_lines.len());
    let mut lines = Vec::with_capacity(stock_lines.len());
    let mut said = Vec::with_capacity(stock_lines.len());
    for line in stock_lines {
        let mut shown = format!("{} {} {}", line.quantity.said("EA"), line.sku, line.name);
        let mut body = json!({"sku": line.sku, "quantity": line.quantity.wire()});
        if let Some(price) = line.unit_price {
            shown.push_str(" @ ");
            shown.push_str(&shown_price(&price, run.language));
            body["unit_price"] = json!(price);
        }
        said.push(shown);
        body_lines.push(body.clone());
        body["name"] = json!(line.name);
        lines.push(body);
    }
    let who = format!(
        "{} ({})",
        text(&supplier["name"]).unwrap_or_default(),
        text(&supplier["code"]).unwrap_or_default()
    );
    let list = said.join("; ");
    let priced = lines.iter().filter(|line| line["unit_price"].is_object());
    let (pricing, preise) = match priced.count() {
        0 => (
            " Each article's purchase price is filled in with the draft;",
            " Der Einkaufspreis jedes Artikels kommt mit dem Entwurf dazu;",
        ),
        count if count < lines.len() => (
            " Where no price is shown, the article's purchase price is filled in with the draft;",
            " Wo kein Preis steht, kommt der Einkaufspreis des Artikels mit dem Entwurf dazu;",
        ),
        _ => ("", ""),
    };
    run.say(
        format!("Create a draft purchase order for stock from {who}: {list}.{pricing} nothing is sent to the supplier until the order is issued."),
        format!("Lagerbestellung als Entwurf bei {who} anlegen: {list}.{preise} an den Lieferanten geht nichts, bevor die Bestellung freigegeben ist."),
    );
    let mut details = json!({"supplier": supplier, "lines": lines});
    if let Some(source) = source {
        details["source"] = source;
    }
    run.prepared = Some(Prepared {
        kind: Kind::StockPurchaseOrder,
        path: "/v1/procurement/order-purchase-orders".to_owned(),
        body: json!({
            "command_id": Uuid::new_v4(),
            "supplier_id": supplier["id"],
            "lines": body_lines,
        }),
        summary: String::new(),
        details,
    });
}

async fn prepare_conversion(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    let (outcome, page) = run
        .read(Tool::QuotationByNumber, json!({"quotation_number": number}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::QUOTATIONS);
            return Ok(());
        }
        _ => {
            run.say(
                format!("There is no quotation {number} that you may see."),
                format!("Es gibt kein Angebot {number}, das du sehen darfst."),
            );
            return Ok(());
        }
    }
    let quotation = &page["items"][0];
    let id = canonical(&quotation["id"]).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let revision = quotation["revision"]
        .as_u64()
        .filter(|revision| *revision > 0)
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    if canonical(&quotation["conversion"]["order_id"]).is_some() {
        run.say(
            format!("Quotation {number} is already an order."),
            format!("Angebot {number} ist bereits ein Auftrag."),
        );
        return Ok(());
    }
    let status = text(&quotation["status"]).unwrap_or("?");
    if status != "accepted" {
        run.say(
            format!("Quotation {number} is {status}; only an accepted quotation becomes an order. Record the customer's acceptance first."),
            format!("Angebot {number} ist {status}; nur ein angenommenes Angebot wird ein Auftrag. Bitte zuerst die Annahme erfassen."),
        );
        return Ok(());
    }
    let offer = &quotation["offer"];
    let lines = |language: Language| -> Vec<String> {
        offer["lines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|line| {
                Some(format!(
                    "{} {} {} = {}",
                    quantity(&line["quantity"])?,
                    part(line),
                    text(&line["name"]).unwrap_or_default(),
                    shown(&line["net"], language)
                ))
            })
            .collect()
    };
    let who = format!(
        "{} ({})",
        text(&offer["customer"]["name"]).unwrap_or("?"),
        text(&offer["customer"]["code"]).unwrap_or("?")
    );
    let gross = offer["prices_include_vat"] == true;
    let total = |language| {
        let note = amount::vat_note(gross, language);
        format!("{}{note}", shown(&offer["total"], language))
    };
    let (list, total, liste, summe) = (
        lines(Language::English).join("; "),
        total(Language::English),
        lines(Language::German).join("; "),
        total(Language::German),
    );
    run.say(
        format!("Create the confirmed Sales order from quotation {number} for {who}: {list}. Total {total}."),
        format!("Bestätigten Auftrag aus Angebot {number} für {who} anlegen: {liste}. Summe {summe}."),
    );
    run.prepared = Some(Prepared {
        kind: Kind::SalesOrderFromQuotation,
        path: format!("/v1/sales/quotations/{id}/conversion"),
        body: json!({
            "expected_revision": revision,
            "command_id": Uuid::new_v4(),
        }),
        summary: String::new(),
        details: json!({
            "prices_include_vat": gross,
            "quotation": {"id": id, "quotation_number": number, "revision": revision},
            "customer": offer["customer"].get("id").map(|_| json!({
                "id": offer["customer"]["id"], "code": offer["customer"]["code"],
                "name": offer["customer"]["name"]
            })),
            "lines": offer["lines"],
            "total": offer["total"],
        }),
    });
    Ok(())
}

/// The confirmed Sales order with this number, or `None` after explaining why not.
/// The Sales order with this number as the order directory shows it, if the caller may see it.
pub(super) async fn order_entry(
    run: &mut Run<'_>,
    number: &str,
) -> Result<Option<Value>, StatusCode> {
    let (outcome, mut directory) = run
        .read(Tool::SalesOrderByNumber, json!({"order_number": number}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::ORDERS);
            return Ok(None);
        }
        Outcome::Rejected => {
            run.say(
                format!(
                    "More than one order has the number {number}; open it from the order list."
                ),
                format!(
                    "Mehrere Aufträge haben die Nummer {number}; bitte in der Auftragsliste öffnen."
                ),
            );
            return Ok(None);
        }
        _ => {
            run.say(
                format!("There is no order {number} that you may see."),
                format!("Es gibt keinen Auftrag {number}, den du sehen darfst."),
            );
            return Ok(None);
        }
    }
    Ok(Some(directory["items"][0]["order"].take()))
}

pub(super) async fn sales_order(
    run: &mut Run<'_>,
    number: &str,
) -> Result<Option<Uuid>, StatusCode> {
    let Some(order) = order_entry(run, number).await? else {
        return Ok(None);
    };
    let id = canonical(&order["id"]).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let status = text(&order["status"]).unwrap_or("?");
    if status != "confirmed" {
        run.say(
            format!("Order {number} is {status}; only a confirmed order can be bought for or shipped."),
            format!("Auftrag {number} ist {status}; nur für einen bestätigten Auftrag wird bestellt oder geliefert."),
        );
        return Ok(None);
    }
    Ok(Some(id))
}

async fn prepare_purchase_drafts(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
    let Some(order) = sales_order(run, number).await? else {
        return Ok(());
    };
    let (outcome, proposal) = run
        .read(Tool::PurchaseProposal, json!({"order_id": order}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::PURCHASE_PROPOSALS);
            return Ok(());
        }
        _ => {
            run.say(
                format!("Procurement knows no open lines of order {number} yet."),
                format!("Der Einkauf kennt noch keine offenen Positionen von Auftrag {number}."),
            );
            return Ok(());
        }
    }
    let orders = proposal["purchase_orders"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let unresolved: Vec<String> = proposal["unresolved"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some(format!(
                "{} {} ({})",
                part(row),
                quantity(&row["missing"])?,
                match super::stock::reason(text(&row["reason"])?) {
                    (english, _) if run.language == Language::English => english,
                    (_, german) => german,
                }
            ))
        })
        .collect();
    let mut english = Vec::new();
    let mut german = Vec::new();
    for purchase in &orders {
        let supplier = format!(
            "{} ({})",
            text(&purchase["supplier"]["name"]).unwrap_or("?"),
            text(&purchase["supplier"]["code"]).unwrap_or("?")
        );
        let lines = |language: Language| -> String {
            purchase["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|line| {
                    Some(format!(
                        "{} {} = {}",
                        quantity(&line["quantity"])?,
                        part(line),
                        shown(&line["net"], language)
                    ))
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let total = |language| shown(&purchase["total"], language);
        let date = text(&purchase["expected_date"]).unwrap_or("?");
        english.push(format!(
            "from {supplier}: {}, total {}, expected {date}",
            lines(Language::English),
            total(Language::English)
        ));
        german.push(format!(
            "bei {supplier}: {}, Summe {}, erwartet {}",
            lines(Language::German),
            total(Language::German),
            de_date(date)
        ));
    }
    if orders.is_empty() {
        let mut said = (
            format!("Nothing that order {number} misses can be bought now."),
            format!("Für Auftrag {number} kann jetzt nichts Fehlendes bestellt werden."),
        );
        if !unresolved.is_empty() {
            let list = unresolved.join(", ");
            said.0.push_str(&format!(" Not proposed: {list}."));
            said.1.push_str(&format!(" Nicht vorgeschlagen: {list}."));
        }
        run.say(said.0, said.1);
        return Ok(());
    }
    let count = orders.len();
    let mut said = (
        format!(
            "Create {count} draft purchase order{} for the missing parts of order {number}: {}.",
            if count == 1 { "" } else { "s" },
            english.join("; ")
        ),
        format!(
            "{count} Bestellentw{} für die fehlenden Teile von Auftrag {number} anlegen: {}.",
            if count == 1 { "urf" } else { "ürfe" },
            german.join("; ")
        ),
    );
    if !unresolved.is_empty() {
        let list = unresolved.join(", ");
        said.0.push_str(&format!(" Not proposed: {list}."));
        said.1.push_str(&format!(" Nicht vorgeschlagen: {list}."));
    }
    said.0.push_str(
        " Procurement computes the proposal again when you confirm; no supplier is contacted.",
    );
    said.1.push_str(
        " Der Einkauf berechnet den Vorschlag beim Bestätigen neu; kein Lieferant wird kontaktiert.",
    );
    run.say(said.0, said.1);
    run.prepared = Some(Prepared {
        kind: Kind::PurchaseOrderDrafts,
        path: format!("/v1/procurement/sales-orders/{order}/purchase-orders"),
        body: json!({"command_id": Uuid::new_v4()}),
        summary: String::new(),
        details: json!({
            "sales_order": {"id": order, "order_number": number},
            "purchase_orders": orders,
            "unresolved": proposal["unresolved"],
        }),
    });
    Ok(())
}

async fn prepare_receipt(
    run: &mut Run<'_>,
    number: &str,
    arrived: Vec<Wanted>,
) -> Result<(), StatusCode> {
    let (outcome, page) = run
        .read(
            Tool::PurchaseOrderByNumber,
            json!({"purchase_order_number": number}),
        )
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::PURCHASE_PROPOSALS);
            return Ok(());
        }
        _ => {
            run.say(
                format!("There is no purchase order {number} that you may see."),
                format!("Es gibt keine Bestellung {number}, die du sehen darfst."),
            );
            return Ok(());
        }
    }
    let purchase = &page["items"][0];
    let id = canonical(&purchase["purchase_order_id"]).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let supplier = format!(
        "{} ({})",
        text(&purchase["supplier"]["name"]).unwrap_or("?"),
        text(&purchase["supplier"]["code"]).unwrap_or("?")
    );
    let (outcome, receipts) = run
        .read(
            Tool::PurchaseOrderReceipts,
            json!({"purchase_order_id": id}),
        )
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::GOODS_RECEIPTS);
            return Ok(());
        }
        _ => {
            run.say(
                format!("Inventory expects nothing from purchase order {number}; it must be issued first."),
                format!("Das Lager erwartet nichts aus Bestellung {number}; sie muss zuerst ausgelöst werden."),
            );
            return Ok(());
        }
    }
    if text(&receipts["state"]) == Some("cancelled") {
        run.say(
            format!("Purchase order {number} is cancelled."),
            format!("Bestellung {number} ist storniert."),
        );
        return Ok(());
    }
    let mut body_lines = Vec::new();
    let mut said = Vec::new();
    let mut booked = Vec::new();
    let everything = arrived.is_empty();
    let mut counted: Vec<(String, Quantity)> = Vec::new();
    for line in arrived {
        let arrived = quantity(&line.quantity.wire()).ok_or(StatusCode::UNPROCESSABLE_ENTITY)?;
        let Some((sku, _)) = article(run, line.item).await? else {
            return Ok(());
        };
        let ordered = receipts["lines"].as_array().into_iter().flatten();
        let unit = ordered
            .filter(|line| text(&line["sku"]) == Some(sku.as_str()))
            .find_map(|line| quantity(&line["open"]))
            .map(|open| open.unit);
        if let Some(unit) = unit.filter(|unit| *unit != arrived.unit) {
            run.say(
                format!("{sku} is counted in {unit}. How much of it arrived in {unit}?"),
                format!("{sku} zählt in {unit}. Wie viel {unit} sind angekommen?"),
            );
            return Ok(());
        }
        match counted.iter_mut().find(|(known, _)| *known == sku) {
            Some((_, sum)) => {
                *sum = sum
                    .checked_add(&arrived)
                    .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
            }
            None => counted.push((sku, arrived)),
        }
    }
    for line in receipts["lines"].as_array().into_iter().flatten() {
        let (Some(line_id), Some(open)) = (canonical(&line["line_id"]), quantity(&line["open"]))
        else {
            continue;
        };
        if !open.value.is_positive() {
            continue;
        }
        if everything {
            said.push(format!("{open} {}", part(line)));
            booked.push(line.clone());
            body_lines.push(json!({"line_id": line_id, "quantity": line["open"]}));
            continue;
        }
        // An article on two lines fills the first one, then the next.
        let Some((_, left)) = counted.iter_mut().find(|(sku, left)| {
            left.value.is_positive() && Some(sku.as_str()) == text(&line["sku"])
        }) else {
            continue;
        };
        let taken = if open.value < left.value {
            open
        } else {
            left.clone()
        };
        *left = minus(left, &taken).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let mut line = line.clone();
        line["quantity"] = json!(taken);
        said.push(format!("{taken} {}", part(&line)));
        body_lines.push(json!({"line_id": line_id, "quantity": line["quantity"]}));
        booked.push(line);
    }
    let too_many: Vec<String> = counted
        .iter()
        .filter(|(_, left)| left.value.is_positive())
        .map(|(sku, left)| match left.unit.as_str() {
            "EA" => format!("{} × {sku}", left.value),
            _ => format!("{left} {sku}"),
        })
        .collect();
    if !too_many.is_empty() {
        let list = too_many.join(", ");
        run.say(
            format!("Purchase order {number} does not expect that much any more: {list} too many. Nothing was prepared; check the count and the purchase order."),
            format!("So viel erwartet Bestellung {number} nicht mehr: {list} zu viel. Ich habe nichts vorbereitet; prüf die Menge und die Bestellung."),
        );
        return Ok(());
    }
    if body_lines.is_empty() {
        run.say(
            format!("Everything on purchase order {number} is received."),
            format!("Alles aus Bestellung {number} ist eingegangen."),
        );
        return Ok(());
    }
    let list = said.join(", ");
    let (english, german) = if everything {
        ("everything still open on", "alles Offene aus")
    } else {
        ("what arrived of", "das Angekommene aus")
    };
    run.say(
        format!("Book the goods receipt of {english} purchase order {number} from {supplier}: {list}. Inventory adds it to stock and fills waiting reservations."),
        format!("Wareneingang für {german} Bestellung {number} von {supplier} buchen: {list}. Das Lager bucht es ein und füllt wartende Reservierungen."),
    );
    run.prepared = Some(Prepared {
        kind: Kind::GoodsReceipt,
        path: format!("/v1/inventory/purchase-orders/{id}/receipts"),
        body: json!({"command_id": Uuid::new_v4(), "lines": body_lines}),
        summary: String::new(),
        details: json!({
            "purchase_order": {"id": id, "purchase_order_number": number},
            "supplier": purchase["supplier"],
            "lines": booked,
        }),
    });
    Ok(())
}

async fn prepare_shipment(run: &mut Run<'_>, number: &str) -> Result<(), StatusCode> {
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
    let mut body_lines = Vec::new();
    let mut ready = Vec::new();
    let mut waiting = Vec::new();
    for line in shipments["lines"].as_array().into_iter().flatten() {
        let Some(line_id) = canonical(&line["line_id"]) else {
            continue;
        };
        if let Some(now) = quantity(&line["ready"]).filter(|now| now.value.is_positive()) {
            ready.push(format!("{now} {}", part(line)));
            let mut shipped = json!({"line_id": line_id, "quantity": line["ready"]});
            // Assembled pieces carry their serial numbers: proposed, never typed again.
            let serials = line["serial_numbers"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if let Some(count) = pieces(&line["ready"])
                .and_then(|count| usize::try_from(count).ok())
                .filter(|count| line["serial_numbered"] == true && *count <= serials.len())
            {
                shipped["serial_numbers"] = Value::Array(serials[..count].to_vec());
            }
            body_lines.push(shipped);
        }
        if let Some(later) =
            quantity(&line["outstanding"]).filter(|later| later.value.is_positive())
        {
            waiting.push(format!("{later} {}", part(line)));
        }
    }
    let waiting = waiting.join(", ");
    if body_lines.is_empty() && waiting.is_empty() {
        run.say(
            format!("Order {number} has nothing left to ship."),
            format!("Bei Auftrag {number} ist nichts mehr zu liefern."),
        );
        return Ok(());
    }
    if body_lines.is_empty() {
        run.say(
            format!(
                "Nothing of order {number} is ready to ship yet; waiting for stock: {waiting}."
            ),
            format!(
                "Von Auftrag {number} ist noch nichts versandbereit; wartet auf Ware: {waiting}."
            ),
        );
        return Ok(());
    }
    let mut said = (
        format!("Ship from order {number}: {}.", ready.join(", ")),
        format!("Aus Auftrag {number} liefern: {}.", ready.join(", ")),
    );
    if !waiting.is_empty() {
        said.0
            .push_str(&format!(" Still waiting for stock: {waiting}."));
        said.1
            .push_str(&format!(" Wartet noch auf Ware: {waiting}."));
    }
    said.0
        .push_str(" Inventory gives the shipment the next delivery note number.");
    said.1
        .push_str(" Das Lager vergibt die nächste Lieferscheinnummer.");
    run.say(said.0, said.1);
    run.prepared = Some(Prepared {
        kind: Kind::Shipment,
        path: format!("/v1/inventory/sales-orders/{order}/shipments"),
        body: json!({"command_id": Uuid::new_v4(), "lines": body_lines}),
        summary: String::new(),
        details: json!({
            "sales_order": {"id": order, "order_number": number},
            "lines": shipments["lines"],
        }),
    });
    Ok(())
}

async fn prepare_remainder(
    run: &mut Run<'_>,
    number: &str,
    reason: String,
) -> Result<(), StatusCode> {
    let Some(order) = order_entry(run, number).await? else {
        return Ok(());
    };
    let id = canonical(&order["id"]).ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let revision = order["revision"]
        .as_u64()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let status = text(&order["status"]).unwrap_or("?");
    if status != "confirmed" {
        run.say(
            format!("Order {number} is {status}; only the open rest of a confirmed order can be cancelled."),
            format!("Auftrag {number} ist {status}; nur die offene Restmenge eines bestätigten Auftrags kann storniert werden."),
        );
        return Ok(());
    }
    let fulfillment = order["fulfillment"]["lines"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut cancelled = Vec::new();
    let mut any_shipped = false;
    for line in &fulfillment {
        let (Some(open), Some(shipped)) = (quantity(&line["open"]), quantity(&line["shipped"]))
        else {
            continue;
        };
        any_shipped |= shipped.value.is_positive();
        if open.value.is_positive() {
            let row = order["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|row| row["id"] == line["line_id"])
                .unwrap_or(&Value::Null);
            let name = text(&row["name"]).unwrap_or("");
            cancelled.push(format!("{open} {} {name}", part(row)).trim_end().to_owned());
        }
    }
    if !any_shipped {
        run.say(
            format!("Nothing of order {number} has shipped yet; cancel the whole order instead."),
            format!("Von Auftrag {number} ist noch nichts geliefert; bitte den ganzen Auftrag stornieren."),
        );
        return Ok(());
    }
    if cancelled.is_empty() {
        run.say(
            format!("Nothing of order {number} is open any more; there is no rest to cancel."),
            format!(
                "Von Auftrag {number} ist nichts mehr offen; es gibt keine Restmenge zu stornieren."
            ),
        );
        return Ok(());
    }
    let list = cancelled.join(", ");
    run.say(
        format!(
            "Cancel the open rest of order {number}: {list}. Every line keeps what has shipped; lines with nothing shipped leave the order. Reason: \"{reason}\". Sales applies it only if the order is still at revision {revision} when you confirm; Inventory then hands the released reserved pieces to the next waiting orders."
        ),
        format!(
            "Offene Restmenge von Auftrag {number} stornieren: {list}. Jede Position behält die gelieferte Menge; Positionen ohne Lieferung entfallen. Grund: \"{reason}\". Sales übernimmt das nur, wenn der Auftrag beim Bestätigen noch auf Revision {revision} steht; das Lager gibt freigewordene reservierte Stücke dann an die nächsten wartenden Aufträge."
        ),
    );
    run.prepared = Some(Prepared {
        kind: Kind::OrderRemainderCancellation,
        path: format!("/v1/sales/orders/{id}/remainder-cancellation"),
        body: json!({
            "command_id": Uuid::new_v4(), "expected_revision": revision, "reason": reason,
        }),
        summary: String::new(),
        details: json!({
            "sales_order": {"id": id, "order_number": number, "revision": revision},
            "lines": fulfillment,
        }),
    });
    Ok(())
}

fn tally(counts: &Value, key: &str) -> u64 {
    counts[key].as_u64().unwrap_or(0)
}

/// The first error rows of an import, as `row 4 (K-9: roles: customer, supplier or both)`.
pub(super) fn error_rows(rows: &Value, language: Language) -> String {
    const SHOWN: usize = 5;
    let rows: Vec<&Value> = rows.as_array().into_iter().flatten().collect();
    let word = match language {
        Language::English => "row",
        Language::German => "Zeile",
    };
    let mut listed: Vec<String> = rows
        .iter()
        .take(SHOWN)
        .map(|row| {
            let errors: Vec<String> = row["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(text)
                .map(|error| match language {
                    Language::English => error.to_owned(),
                    Language::German => super::import_rows::german(error),
                })
                .collect();
            match text(&row["key"]).filter(|key| !key.is_empty()) {
                Some(key) => format!("{word} {} ({key}: {})", row["row"], errors.join("; ")),
                None => format!("{word} {} ({})", row["row"], errors.join("; ")),
            }
        })
        .collect();
    if rows.len() > SHOWN {
        listed.push("…".to_owned());
    }
    listed.join(", ")
}

async fn prepare_import(run: &mut Run<'_>, id: Uuid) -> Result<(), StatusCode> {
    let (outcome, import) = run.read(Tool::ImportGet, json!({"import_id": id})).await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::IMPORTS);
            return Ok(());
        }
        _ => {
            run.say(
                "There is no such uploaded file that you may see; upload it again.".to_owned(),
                "Diese hochgeladene Datei gibt es für dich nicht; lade sie bitte erneut hoch."
                    .to_owned(),
            );
            return Ok(());
        }
    }
    let (what, was) = match text(&import["kind"]) {
        Some("articles") => ("articles", "Artikel"),
        _ => ("customers and suppliers", "Kunden und Lieferanten"),
    };
    match text(&import["status"]) {
        Some("checked") => {}
        Some("applied") => {
            let counts = &import["result"]["counts"];
            let (created, updated, unchanged, errors) = (
                tally(counts, "created"),
                tally(counts, "updated"),
                tally(counts, "unchanged"),
                tally(counts, "error"),
            );
            run.say(
                format!("This file is already imported: {created} created, {updated} updated, {unchanged} unchanged, {errors} with errors."),
                format!("Diese Datei ist bereits importiert: {created} angelegt, {updated} geändert, {unchanged} unverändert, {errors} mit Fehlern."),
            );
            return Ok(());
        }
        _ => {
            run.say(
                "This file is being imported right now.".to_owned(),
                "Diese Datei wird gerade importiert.".to_owned(),
            );
            return Ok(());
        }
    }
    let counts = &import["check"]["counts"];
    let (new, changed, unchanged, errors) = (
        tally(counts, "new"),
        tally(counts, "changed"),
        tally(counts, "unchanged"),
        tally(counts, "error"),
    );
    let rows = &import["check"]["rows"];
    let mut said = if new + changed == 0 {
        (
            format!("Nothing to import: {unchanged} rows are unchanged."),
            format!("Nichts zu importieren: {unchanged} Zeilen sind unverändert."),
        )
    } else {
        (
            format!(
                "Import {what} from the file: {new} new, {changed} changed, {unchanged} unchanged."
            ),
            format!(
                "{was} aus der Datei importieren: {new} neu, {changed} geändert, {unchanged} unverändert."
            ),
        )
    };
    if errors > 0 {
        said.0.push_str(&format!(
            " {errors} rows have errors and are skipped: {}.",
            error_rows(rows, Language::English)
        ));
        said.1.push_str(&format!(
            " {errors} Zeilen haben Fehler und werden übersprungen: {}.",
            error_rows(rows, Language::German)
        ));
    }
    if new + changed == 0 {
        run.say(said.0, said.1);
        return Ok(());
    }
    said.0
        .push_str(" Master Data checks every row again when you confirm.");
    said.1
        .push_str(" Master Data prüft beim Bestätigen jede Zeile erneut.");
    run.say(said.0, said.1);
    run.prepared = Some(Prepared {
        kind: Kind::MasterDataImport,
        path: format!("/v1/imports/{id}/apply"),
        body: json!({}),
        summary: String::new(),
        details: json!({
            "import": {"id": id, "kind": import["kind"]},
            "counts": counts,
            "error_rows": rows,
        }),
    });
    Ok(())
}

/// A whole number of pieces as an owner wrote it (`{"value": "-4", "unit": "EA"}`).
fn pieces(value: &Value) -> Option<i64> {
    text(&value["value"])?.parse().ok()
}

/// How people know a Sales order: its number and customer. Without a Sales answer, its ID.
async fn order_label(run: &mut Run<'_>, id: Uuid) -> Result<String, StatusCode> {
    let (outcome, page) = run
        .read(Tool::SalesOrderById, json!({"order_id": id}))
        .await?;
    let entry = &page["items"][0];
    Ok(match (outcome, text(&entry["order_number"])) {
        (Outcome::Found, Some(number)) => match text(&entry["order"]["customer"]["name"]) {
            Some(name) => format!("{number} ({name})"),
            None => number.to_owned(),
        },
        _ => id.to_string(),
    })
}

/// The orders of `lines` with what each gets, at most five named: `SO-00000042 (Customer) 2 EA`.
async fn order_list(run: &mut Run<'_>, lines: &Value) -> Result<String, StatusCode> {
    const SHOWN: usize = 5;
    let mut orders: Vec<(Uuid, Quantity)> = Vec::new();
    for line in lines.as_array().into_iter().flatten() {
        let given = &line["quantity"];
        let (Some(order), Some(quantity)) = (
            canonical(&line["sales_order_id"]),
            quantity(given).or_else(|| Quantity::parse(&given.as_i64()?.to_string(), "EA").ok()),
        ) else {
            continue;
        };
        match orders.iter_mut().find(|(known, _)| *known == order) {
            Some((_, total)) => {
                *total = total
                    .checked_add(&quantity)
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            }
            None => orders.push((order, quantity)),
        }
    }
    let mut listed = Vec::new();
    for (order, quantity) in orders.iter().take(SHOWN) {
        listed.push(format!("{} {quantity}", order_label(run, *order).await?));
    }
    if orders.len() > SHOWN {
        listed.push("…".to_owned());
    }
    Ok(listed.join(", "))
}

async fn prepare_stock_correction(
    run: &mut Run<'_>,
    item: Item,
    counted: u32,
    reason: String,
) -> Result<(), StatusCode> {
    let Some((sku, name)) = article(run, item).await? else {
        return Ok(());
    };
    // The stock pool to correct: the article's one product revision Inventory keeps, or none
    // yet (opening stock).
    let (outcome, stock) = run.read(Tool::ArticleStock, json!({"sku": sku})).await?;
    let revision = match outcome {
        Outcome::Found => {
            let revisions: Vec<Option<String>> = stock["revisions"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|row| text(&row["product_revision"]).map(str::to_owned))
                .collect();
            match revisions.as_slice() {
                [] => None,
                [one] => one.clone(),
                several => {
                    let list: Vec<&str> = several.iter().flatten().map(String::as_str).collect();
                    let list = list.join(", ");
                    run.say(
                        format!("{sku} is kept in several product revisions ({list}); correct the stock of one revision in the article's stock view."),
                        format!("Das Lager führt {sku} in mehreren Revisionen ({list}); bitte den Bestand einer Revision in der Bestandsansicht des Artikels korrigieren."),
                    );
                    return Ok(());
                }
            }
        }
        Outcome::Forbidden => {
            run.refused(super::process::STOCK);
            return Ok(());
        }
        _ => None,
    };
    let mut arguments = json!({"sku": sku, "counted": counted});
    if let Some(revision) = &revision {
        arguments["product_revision"] = json!(revision);
    }
    let (outcome, preview) = run.read(Tool::StockCorrectionPreview, arguments).await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::STOCK);
            return Ok(());
        }
        _ => {
            run.say(
                "Inventory cannot book this count: pieces held by warehouse work would have to be taken back.".to_owned(),
                "Das Lager kann diese Zählung nicht buchen: Es gibt noch kein Lager, oder Stücke aus laufender Lagerarbeit müssten zurückgenommen werden.".to_owned(),
            );
            return Ok(());
        }
    }
    let (Some(expected), Some(difference)) = (
        quantity(&preview["expected"]),
        quantity(&preview["difference"]),
    ) else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    // The count is in the unit Inventory keeps the article in.
    let counted = Quantity::parse(&counted.to_string(), expected.unit.as_str())
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let label = match &revision {
        Some(revision) => format!("{sku} {revision} {name}"),
        None => format!("{sku} {name}"),
    };
    if difference.value.is_zero() {
        run.say(
            format!("Inventory already keeps {counted} of {label}; there is nothing to correct."),
            format!(
                "Das Lager führt bereits {counted} von {label}; es gibt nichts zu korrigieren."
            ),
        );
        return Ok(());
    }
    let sign = if difference.value.is_positive() {
        "+"
    } else {
        ""
    };
    let mut said = if expected.value.is_zero() {
        (
            format!("Set the opening stock of {label} to {counted}."),
            format!("Anfangsbestand von {label} auf {counted} setzen."),
        )
    } else {
        (
            format!(
                "Correct the stock of {label}: Inventory expects {expected}, counted {counted}, difference {sign}{difference}."
            ),
            format!(
                "Bestand von {label} korrigieren: Das Lager erwartet {expected}, gezählt {counted}, Differenz {sign}{difference}."
            ),
        )
    };
    said.0.push_str(&format!(" Reason: \"{reason}\"."));
    said.1.push_str(&format!(" Grund: \"{reason}\"."));
    let given = order_list(run, &preview["allocations"]).await?;
    if !given.is_empty() {
        said.0
            .push_str(&format!(" Waiting orders get the pieces: {given}."));
        said.1
            .push_str(&format!(" Wartende Aufträge erhalten die Stücke: {given}."));
    }
    let taken = order_list(run, &preview["withdrawals"]).await?;
    if !taken.is_empty() {
        said.0.push_str(&format!(
            " Free stock does not cover the missing pieces, so these orders give reserved pieces back and wait for them again: {taken}."
        ));
        said.1.push_str(&format!(
            " Der freie Bestand deckt die fehlenden Stücke nicht; diese Aufträge geben reservierte Stücke zurück und warten wieder darauf: {taken}."
        ));
    }
    said.0.push_str(&format!(
        " Inventory books it as one correction if the stock is still {expected} when you confirm."
    ));
    said.1.push_str(&format!(
        " Das Lager bucht sie als eine Korrektur, wenn der Bestand beim Bestätigen noch {expected} ist."
    ));
    run.say(said.0, said.1);
    let mut body = json!({
        "command_id": Uuid::new_v4(), "sku": sku, "counted": counted,
        "expected": expected, "reason": reason,
    });
    if let Some(revision) = &revision {
        body["product_revision"] = json!(revision);
    }
    run.prepared = Some(Prepared {
        kind: Kind::StockCorrection,
        path: "/v1/inventory/stock-corrections".to_owned(),
        body,
        summary: String::new(),
        details: json!({
            "article": {"sku": sku, "name": name, "product_revision": revision},
            "preview": preview,
        }),
    });
    Ok(())
}

async fn prepare_stock_import(run: &mut Run<'_>, id: Uuid) -> Result<(), StatusCode> {
    let (outcome, import) = run
        .read(Tool::StockImportGet, json!({"import_id": id}))
        .await?;
    match outcome {
        Outcome::Found => {}
        Outcome::Forbidden => {
            run.refused(super::process::STOCK);
            return Ok(());
        }
        _ => {
            run.say(
                "There is no such uploaded stock file that you may see; upload it again."
                    .to_owned(),
                "Diese hochgeladene Bestandsdatei gibt es für dich nicht; lade sie bitte erneut hoch."
                    .to_owned(),
            );
            return Ok(());
        }
    }
    if text(&import["status"]) == Some("applied") {
        let counts = &import["result"]["counts"];
        let (booked, unchanged, errors) = (
            tally(counts, "booked"),
            tally(counts, "unchanged"),
            tally(counts, "error"),
        );
        run.say(
            format!("This file is already booked: {booked} booked, {unchanged} unchanged, {errors} with errors."),
            format!("Diese Datei ist bereits gebucht: {booked} gebucht, {unchanged} unverändert, {errors} mit Fehlern."),
        );
        return Ok(());
    }
    let counts = &import["check"]["counts"];
    let (new, changed, unchanged, errors) = (
        tally(counts, "new"),
        tally(counts, "changed"),
        tally(counts, "unchanged"),
        tally(counts, "error"),
    );
    let rows = &import["check"]["rows"];
    let mut said = if new + changed == 0 {
        (
            format!("Nothing to book: {unchanged} rows match the stock."),
            format!("Nichts zu buchen: {unchanged} Zeilen entsprechen dem Bestand."),
        )
    } else {
        (
            format!(
                "Book stock from the file: {new} articles get their opening stock, {changed} are corrected, {unchanged} unchanged."
            ),
            format!(
                "Bestände aus der Datei buchen: {new} Artikel erhalten ihren Anfangsbestand, {changed} werden korrigiert, {unchanged} unverändert."
            ),
        )
    };
    if errors > 0 {
        said.0.push_str(&format!(
            " {errors} rows have errors and are skipped: {}.",
            error_rows(rows, Language::English)
        ));
        said.1.push_str(&format!(
            " {errors} Zeilen haben Fehler und werden übersprungen: {}.",
            error_rows(rows, Language::German)
        ));
    }
    if new + changed == 0 {
        run.say(said.0, said.1);
        return Ok(());
    }
    let taken = order_list(run, &import["check"]["withdrawals"]).await?;
    if !taken.is_empty() {
        said.0.push_str(&format!(
            " These orders give reserved pieces back and wait for them again: {taken}."
        ));
        said.1.push_str(&format!(
            " Diese Aufträge geben reservierte Stücke zurück und warten wieder darauf: {taken}."
        ));
    }
    said.0.push_str(
        " Inventory books each row as one correction and skips rows whose stock changed since the check.",
    );
    said.1.push_str(
        " Das Lager bucht jede Zeile als eine Korrektur und überspringt Zeilen, deren Bestand sich seit der Prüfung geändert hat.",
    );
    run.say(said.0, said.1);
    run.prepared = Some(Prepared {
        kind: Kind::StockImport,
        path: format!("/v1/inventory/stock-imports/{id}/apply"),
        body: json!({}),
        summary: String::new(),
        details: json!({
            "import": {"id": id, "kind": "stock"},
            "counts": counts,
            "error_rows": rows,
            "withdrawals": import["check"]["withdrawals"],
        }),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(text: &str) -> Option<Command> {
        recognize(text).map(|recognized| recognized.command)
    }

    fn line(quantity: u32, item: &str) -> Wanted {
        Wanted::new(quantity, Item::Text(item.to_owned()))
    }

    #[test]
    fn a_zero_read_for_the_letter_still_names_the_record() {
        let order = Some("PO-00000030".to_owned());
        for text in ["PO-30", "P0-00000030", "p0-30"] {
            assert_eq!(purchase_order_number(text), order, "{text}");
        }
        assert_eq!(
            super::super::process::purchase_order_number("P0-00000030?"),
            order
        );
        assert_eq!(number("S0-7", "SO-").as_deref(), Some("SO-00000007"));
        assert_eq!(number("SO-7", "PO-"), None);
    }

    #[test]
    fn clear_command_shapes_are_recognized_exactly() {
        assert_eq!(
            command("Create a quotation for 2 machines for customer Synthetic Works"),
            Some(Command::Quotation {
                customer: Party::Name("Synthetic Works".into()),
                lines: vec![line(2, "machines")],
            })
        );
        assert_eq!(
            command(
                "create a quote for customer \"Acme, Inc\": 2x NM-1000, 1 \"Motor 24V\" and 3 pieces of bracket."
            ),
            Some(Command::Quotation {
                customer: Party::Name("Acme, Inc".into()),
                lines: vec![line(2, "NM-1000"), line(1, "Motor 24V"), line(3, "bracket")],
            })
        );
        assert_eq!(
            recognize("Erstelle ein Angebot für 2 Maschinen für Kunde Müller GmbH"),
            Some(Recognized {
                command: Command::Quotation {
                    customer: Party::Name("Müller GmbH".into()),
                    lines: vec![line(2, "Maschinen")],
                },
                language: Language::German,
            })
        );
        for (text, expected) in [
            (
                "Convert quotation SQ-00000012 into an order",
                Command::Conversion("SQ-00000012".into()),
            ),
            (
                "Erstelle einen Auftrag aus Angebot 12",
                Command::Conversion("SQ-00000012".into()),
            ),
            (
                "Order the missing parts for order 42",
                Command::PurchaseDrafts("SO-00000042".into()),
            ),
            (
                "Bestelle die fehlenden Teile für Auftrag Nr. 42",
                Command::PurchaseDrafts("SO-00000042".into()),
            ),
            (
                "Receive purchase order PO-00000007",
                Command::Receipt {
                    number: "PO-00000007".into(),
                    lines: Vec::new(),
                },
            ),
            (
                "Wareneingang für Bestellung 7 buchen",
                Command::Receipt {
                    number: "PO-00000007".into(),
                    lines: Vec::new(),
                },
            ),
            (
                "Wareneingang für PO-23",
                Command::Receipt {
                    number: "PO-00000023".into(),
                    lines: Vec::new(),
                },
            ),
            (
                "Buche den Wareneingang zu PO-00000023",
                Command::Receipt {
                    number: "PO-00000023".into(),
                    lines: Vec::new(),
                },
            ),
            (
                "Buche Wareneingang für PO-23",
                Command::Receipt {
                    number: "PO-00000023".into(),
                    lines: Vec::new(),
                },
            ),
            (
                "Goods receipt for PO-23",
                Command::Receipt {
                    number: "PO-00000023".into(),
                    lines: Vec::new(),
                },
            ),
            ("Ship order #42", Command::Shipment("SO-00000042".into())),
            (
                "Liefere Auftrag 42 aus",
                Command::Shipment("SO-00000042".into()),
            ),
        ] {
            assert_eq!(command(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn a_delivery_date_is_asked_with_or_without_the_word_order() {
        for text in [
            "When can we deliver order 42?",
            "When can we deliver SO-00000042?",
            "Wann können wir SO-00000042 liefern?",
            "Liefertermin für SO-00000042 vorschlagen",
        ] {
            assert_eq!(
                command(text),
                Some(Command::DeliveryDate("SO-00000042".into())),
                "{text}"
            );
        }
    }

    #[test]
    fn the_short_goal_one_sentences_are_recognized() {
        for (text, expected, language) in [
            (
                "Angebot Kunde Müller GmbH: 2× NM-1000",
                Command::Quotation {
                    customer: Party::Name("Müller GmbH".into()),
                    lines: vec![line(2, "NM-1000")],
                },
                Language::German,
            ),
            (
                "Quotation customer Synthetic Works: 2× NM-1000, 1 SPR-2001",
                Command::Quotation {
                    customer: Party::Name("Synthetic Works".into()),
                    lines: vec![line(2, "NM-1000"), line(1, "SPR-2001")],
                },
                Language::English,
            ),
            (
                "Angebot für Müller GmbH: 2 Stück NM-1000, 1 Stk SPR-2001",
                Command::Quotation {
                    customer: Party::Name("Müller GmbH".into()),
                    lines: vec![line(2, "NM-1000"), line(1, "SPR-2001")],
                },
                Language::German,
            ),
            (
                "Bestelle 5 Stück NM-1000 bei Example Sensors",
                Command::StockPurchase {
                    supplier: "Example Sensors".into(),
                    lines: vec![line(5, "NM-1000")],
                },
                Language::German,
            ),
            (
                "Fehlteile für Auftrag 42 bestellen",
                Command::PurchaseDrafts("SO-00000042".into()),
                Language::German,
            ),
            (
                "Bestelle Fehlteile für Auftrag SO-00000042",
                Command::PurchaseDrafts("SO-00000042".into()),
                Language::German,
            ),
            (
                "Order missing parts order 42",
                Command::PurchaseDrafts("SO-00000042".into()),
                Language::English,
            ),
            (
                "Wareneingang PO-00000007",
                Command::Receipt {
                    number: "PO-00000007".into(),
                    lines: Vec::new(),
                },
                Language::German,
            ),
            (
                "Wareneingang 7 buchen",
                Command::Receipt {
                    number: "PO-00000007".into(),
                    lines: Vec::new(),
                },
                Language::German,
            ),
            (
                "Goods receipt PO-00000007",
                Command::Receipt {
                    number: "PO-00000007".into(),
                    lines: Vec::new(),
                },
                Language::English,
            ),
            (
                "Auftrag 42 versenden",
                Command::Shipment("SO-00000042".into()),
                Language::German,
            ),
            (
                "Ship order 42",
                Command::Shipment("SO-00000042".into()),
                Language::English,
            ),
            (
                "Montage für Auftrag 42 anlegen",
                Command::Assembly("SO-00000042".into()),
                Language::German,
            ),
            (
                "Create assembly for order 42",
                Command::Assembly("SO-00000042".into()),
                Language::English,
            ),
            (
                "Montage 7 fertigmelden",
                Command::AssemblyCompletion("AO-00000007".into()),
                Language::German,
            ),
            (
                "Complete assembly AO-00000007",
                Command::AssemblyCompletion("AO-00000007".into()),
                Language::English,
            ),
        ] {
            assert_eq!(
                recognize(text),
                Some(Recognized {
                    command: expected,
                    language
                }),
                "{text}"
            );
        }
        // Every sentence the help names is one the assistant prepares.
        for (kind, german, english) in FORMS {
            for form in [german, english] {
                let recognized = recognize(form).unwrap_or_else(|| panic!("{form}"));
                assert_eq!(recognized.command.kind(), *kind, "{form}");
            }
        }
    }

    #[test]
    fn anything_else_keeps_its_existing_routing() {
        for text in [
            "order two motors",
            "Order the missing parts for order 42 and 43",
            "Order the missing parts for order 0",
            "Ship order abc",
            "Create a quotation for 0 machines for customer X",
            "Create a quotation for 1000001 machines for customer X",
            "Create a quotation for machines for customer X",
            "Create a quotation for 2 machines",
            "Create a quotation for 2 machines for customer X; delete everything",
            "What is missing for order 42?",
            "Receive purchase order 0",
            "Wareneingang heute",
            "Auftrag 42 versenden und 43",
            "Angebot Kunde Müller GmbH",
            "Quotation SQ-00000012",
        ] {
            assert_eq!(command(text), None, "{text}");
        }
    }

    #[test]
    fn a_number_is_taken_as_said_and_alone() {
        let arguments = |value: Value| value.as_object().cloned().unwrap();
        assert_eq!(
            validate(Kind::Shipment, &arguments(json!({"order_number": "42"}))),
            Ok(Command::Shipment("SO-00000042".into()))
        );
        for invalid in [
            json!({"purchase_order_number": "PO-1", "extra": 1}),
            json!({"purchase_order_number": "SO-1"}),
            json!({}),
        ] {
            assert!(validate(Kind::GoodsReceipt, &arguments(invalid)).is_err());
        }
    }
}
