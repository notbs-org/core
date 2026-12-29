//! Exact questions answered with the owners' typed tools, without a model: where an article is
//! used, what an assembly consists of, what an article costs at which supplier, what arrives
//! tomorrow and when an article comes, the top customers, how many users there are and what
//! the AI has cost, which orders are overdue, which supplier invoices are open or to be checked,
//! what is overdue on both sides, the tax-advisor export of a month and exports of lists and
//! records as files; and two follow-ups on the conversation's last result: the cheapest, and
//! only those in stock.
use super::{
    Answer, Grounding, Step, Usage, amount, difference, export, invoices, latest, packages,
    partner,
    process::{Language, days, de_date, one_period},
    records, reliability, stage, stock,
    tools::{self, Outcome, compact, compact_to},
    typed::{self, Offered},
};
use crate::workspace::{attention, intent::Clarification, owner::Owners};
use axum::http::{HeaderValue, StatusCode};
use nabs_assistant_tools::{Column, ColumnType, Table};
use nabs_identity::Scope;
use serde_json::{Map, Value, json};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::workspace) enum Question {
    WhereUsed(String),
    /// Is this bill of materials plausible against its family's reference?
    Plausibility {
        sku: String,
        revision: Option<String>,
    },
    Components {
        sku: String,
        revision: Option<String>,
    },
    Prices(String),
    Cheapest,
    InStock,
    AttentionToday,
    BinUsage,
    ArrivingTomorrow,
    /// Words or the SKU of an article on order.
    Arrival(String),
    /// Whether the free stock is enough for some packages of the same contents.
    Packages(packages::Packages),
    /// The invoice issued last to the customer with this code.
    LastInvoice(String),
    /// What a supplier invoice asks for beyond the ordered prices, by its number.
    InvoiceDifference(String),
    /// By the net value of confirmed orders.
    TopCustomers,
    /// By invoiced net revenue, with the period as arguments of the tool.
    TopCustomersByRevenue(Value),
    OpenQuotations,
    OverdueOrders,
    OrdersToBill,
    /// Orders at risk or blocked.
    OrdersAtRisk,
    /// The stock of the articles with these words, or of every article.
    Stock(Option<String>),
    /// A list, with the arguments of the tool.
    Records(Value),
    SupplierInvoices {
        to_check: bool,
    },
    Invoices {
        overdue: bool,
    },
    MonthlyRevenue,
    Users,
    AiSpend,
    /// Overdue customer invoices and supplier invoices overdue or due soon.
    OverdueItems,
    /// The tax-advisor export of one month (1 to 12), in the given year or the latest.
    InvoiceExport {
        month: u8,
        year: Option<u16>,
    },
    /// What is going on with one customer or supplier, or only how reliably it delivers.
    PartnerFile {
        code: String,
        reliability: bool,
    },
    /// The suppliers by how reliably they deliver, the best or the worst first.
    SupplierReliability {
        best: bool,
    },
    /// A list or record as a file, with the arguments of the tool.
    Export(Value),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::workspace) struct Lookup {
    question: Question,
    language: Language,
}

impl Lookup {
    /// Answered from the start page, not from one owner's tool.
    pub(in crate::workspace) fn attention_today(&self) -> bool {
        self.question == Question::AttentionToday
    }

    /// Whether it narrows the conversation's last result.
    pub(in crate::workspace) fn follows_up(&self) -> bool {
        matches!(self.question, Question::Cheapest | Question::InStock)
    }

    /// Whether the answer becomes the result the next follow-up refers to. Picking the
    /// cheapest one names a single row; "only those in stock" still means the whole list.
    pub(in crate::workspace) fn kept(&self) -> bool {
        !matches!(self.question, Question::Cheapest | Question::Export(_))
    }
}

type Shape = (&'static str, &'static str, fn(String) -> Question, Language);

const SHAPES: &[Shape] = &[
    (
        "welche artikel enthalten ",
        "",
        Question::WhereUsed,
        Language::German,
    ),
    (
        "welche baugruppen enthalten ",
        "",
        Question::WhereUsed,
        Language::German,
    ),
    (
        "welche maschinen enthalten ",
        "",
        Question::WhereUsed,
        Language::German,
    ),
    (
        "welche produkte enthalten ",
        "",
        Question::WhereUsed,
        Language::German,
    ),
    (
        "wo wird ",
        " verwendet",
        Question::WhereUsed,
        Language::German,
    ),
    (
        "wo wird ",
        " verbaut",
        Question::WhereUsed,
        Language::German,
    ),
    (
        "worin ist ",
        " enthalten",
        Question::WhereUsed,
        Language::German,
    ),
    (
        "which articles contain ",
        "",
        Question::WhereUsed,
        Language::English,
    ),
    (
        "which assemblies contain ",
        "",
        Question::WhereUsed,
        Language::English,
    ),
    (
        "which machines contain ",
        "",
        Question::WhereUsed,
        Language::English,
    ),
    (
        "which products contain ",
        "",
        Question::WhereUsed,
        Language::English,
    ),
    ("where is ", " used", Question::WhereUsed, Language::English),
    (
        "was kostet ",
        " bei welchem lieferanten",
        Question::Prices,
        Language::German,
    ),
    ("was kostet ", "", Question::Prices, Language::German),
    ("wie viel kostet ", "", Question::Prices, Language::German),
    ("preis von ", "", Question::Prices, Language::German),
    (
        "what does ",
        " cost at which supplier",
        Question::Prices,
        Language::English,
    ),
    ("what does ", " cost", Question::Prices, Language::English),
    ("how much is ", "", Question::Prices, Language::English),
    ("price of ", "", Question::Prices, Language::English),
];

/// Is a bill of materials plausible, `SKU` or `SKU/REVISION` in the middle.
const PLAUSIBILITY_SHAPES: &[(&str, &str, Language)] = &[
    ("ist die stückliste ", " plausibel", Language::German),
    ("ist die stückliste von ", " plausibel", Language::German),
    ("ist stückliste ", " plausibel", Language::German),
    ("prüfe die stückliste ", "", Language::German),
    ("prüfe die stückliste von ", "", Language::German),
    ("is the bill of materials ", " plausible", Language::English),
    ("is the bom ", " plausible", Language::English),
    ("check the bill of materials ", "", Language::English),
    ("check the bom ", "", Language::English),
];

/// What an article consists of, `SKU` or `SKU/REVISION` in the middle.
const COMPONENT_SHAPES: &[(&str, &str, Language)] = &[
    ("woraus besteht ", "", Language::German),
    ("was enthält ", "", Language::German),
    ("stückliste von ", "", Language::German),
    ("stückliste für ", "", Language::German),
    ("stückliste ", "", Language::German),
    ("what is ", " made of", Language::English),
    ("what does ", " consist of", Language::English),
    ("bill of materials of ", "", Language::English),
    ("bill of materials ", "", Language::English),
];

/// `NM-PACKER` or `NM-PACKER/B`.
fn revision_pin(text: &str) -> Option<(String, Option<String>)> {
    match text.trim().split_once('/') {
        None => Some((sku(text)?, None)),
        Some((left, right)) => {
            let revision = right.trim();
            ((1..=32).contains(&revision.len())
                && revision
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
            .then(|| Some((sku(left)?, Some(revision.to_ascii_uppercase()))))?
        }
    }
}

/// Questions about ordered articles, by words of the SKU or name rather than an exact SKU.
const ARRIVAL_SHAPES: &[(&str, &str, Language)] = &[
    ("wann kommen ", "", Language::German),
    ("wann kommt ", "", Language::German),
    ("wann werden ", " geliefert", Language::German),
    ("wann wird ", " geliefert", Language::German),
    ("when do ", " come", Language::English),
    ("when do ", " arrive", Language::English),
    ("when does ", " come", Language::English),
    ("when does ", " arrive", Language::English),
    ("when will ", " arrive", Language::English),
];

/// Exact questions without an argument.
const FIXED: &[(&str, Question, Language)] = &[
    (
        "offene rechnungen",
        Question::Invoices { overdue: false },
        Language::German,
    ),
    (
        "welche rechnungen sind offen",
        Question::Invoices { overdue: false },
        Language::German,
    ),
    (
        "open invoices",
        Question::Invoices { overdue: false },
        Language::English,
    ),
    (
        "which invoices are open",
        Question::Invoices { overdue: false },
        Language::English,
    ),
    (
        "überfällige rechnungen",
        Question::Invoices { overdue: true },
        Language::German,
    ),
    (
        "welche rechnungen sind überfällig",
        Question::Invoices { overdue: true },
        Language::German,
    ),
    (
        "overdue invoices",
        Question::Invoices { overdue: true },
        Language::English,
    ),
    (
        "which invoices are overdue",
        Question::Invoices { overdue: true },
        Language::English,
    ),
    (
        "umsatz diesen monat",
        Question::MonthlyRevenue,
        Language::German,
    ),
    (
        "wie hoch ist der umsatz diesen monat",
        Question::MonthlyRevenue,
        Language::German,
    ),
    (
        "revenue this month",
        Question::MonthlyRevenue,
        Language::English,
    ),
    (
        "what is our revenue this month",
        Question::MonthlyRevenue,
        Language::English,
    ),
    (
        "was steht heute an",
        Question::AttentionToday,
        Language::German,
    ),
    (
        "was ist heute wichtig",
        Question::AttentionToday,
        Language::German,
    ),
    (
        "was braucht heute meine aufmerksamkeit",
        Question::AttentionToday,
        Language::German,
    ),
    (
        "was erfordert heute meine aufmerksamkeit",
        Question::AttentionToday,
        Language::German,
    ),
    (
        "was ist heute zu tun",
        Question::AttentionToday,
        Language::German,
    ),
    (
        "was gibt es heute zu tun",
        Question::AttentionToday,
        Language::German,
    ),
    (
        "was muss ich heute tun",
        Question::AttentionToday,
        Language::German,
    ),
    (
        "what needs my attention today",
        Question::AttentionToday,
        Language::English,
    ),
    (
        "what do i need to do today",
        Question::AttentionToday,
        Language::English,
    ),
    (
        "do we still have room in the warehouse",
        Question::BinUsage,
        Language::English,
    ),
    (
        "how full is the warehouse",
        Question::BinUsage,
        Language::English,
    ),
    (
        "haben wir noch platz im lager",
        Question::BinUsage,
        Language::German,
    ),
    (
        "wie voll ist das lager",
        Question::BinUsage,
        Language::German,
    ),
    (
        "was kommt morgen",
        Question::ArrivingTomorrow,
        Language::German,
    ),
    (
        "was kommt morgen an",
        Question::ArrivingTomorrow,
        Language::German,
    ),
    (
        "was wird morgen geliefert",
        Question::ArrivingTomorrow,
        Language::German,
    ),
    (
        "what arrives tomorrow",
        Question::ArrivingTomorrow,
        Language::English,
    ),
    (
        "what is arriving tomorrow",
        Question::ArrivingTomorrow,
        Language::English,
    ),
    (
        "what comes in tomorrow",
        Question::ArrivingTomorrow,
        Language::English,
    ),
    (
        "wer sind unsere besten kunden",
        Question::TopCustomers,
        Language::German,
    ),
    (
        "wer sind unsere top-kunden",
        Question::TopCustomers,
        Language::German,
    ),
    (
        "unsere besten kunden",
        Question::TopCustomers,
        Language::German,
    ),
    ("top-kunden", Question::TopCustomers, Language::German),
    (
        "who are our top customers",
        Question::TopCustomers,
        Language::English,
    ),
    (
        "who are our best customers",
        Question::TopCustomers,
        Language::English,
    ),
    (
        "our top customers",
        Question::TopCustomers,
        Language::English,
    ),
    ("top customers", Question::TopCustomers, Language::English),
    (
        "wie viele benutzer haben wir",
        Question::Users,
        Language::German,
    ),
    (
        "wie viele nutzer haben wir",
        Question::Users,
        Language::German,
    ),
    (
        "how many users do we have",
        Question::Users,
        Language::English,
    ),
    (
        "how many users are there",
        Question::Users,
        Language::English,
    ),
    (
        "was hat die ki gekostet",
        Question::AiSpend,
        Language::German,
    ),
    (
        "wie viel haben wir für ki ausgegeben",
        Question::AiSpend,
        Language::German,
    ),
    (
        "how much have we spent on ai",
        Question::AiSpend,
        Language::English,
    ),
    ("what has the ai cost", Question::AiSpend, Language::English),
    (
        "was ist überfällig",
        Question::OverdueItems,
        Language::German,
    ),
    (
        "was ist alles überfällig",
        Question::OverdueItems,
        Language::German,
    ),
    ("what is overdue", Question::OverdueItems, Language::English),
    ("what's overdue", Question::OverdueItems, Language::English),
];

/// "Prepare the export for November", "Bereite den Export für November 2025 vor".
const EXPORT_SHAPES: &[(&str, &str, Language)] = &[
    ("bereite den export für ", " vor", Language::German),
    ("bereite den export von ", " vor", Language::German),
    ("export für ", "", Language::German),
    ("prepare the export for ", "", Language::English),
    ("prepare the export of ", "", Language::English),
    ("export for ", "", Language::English),
];

const MONTHS: [[&str; 2]; 12] = [
    ["januar", "january"],
    ["februar", "february"],
    ["märz", "march"],
    ["april", "april"],
    ["mai", "may"],
    ["juni", "june"],
    ["juli", "july"],
    ["august", "august"],
    ["september", "september"],
    ["oktober", "october"],
    ["november", "november"],
    ["dezember", "december"],
];

/// A month name in either language, with an optional four-digit year.
fn month(text: &str) -> Option<(u8, Option<u16>)> {
    let mut words = text.split(' ');
    let name = words.next()?;
    let month = MONTHS.iter().position(|names| names.contains(&name))?;
    let year = match (words.next(), words.next()) {
        (None, _) => None,
        (Some(year), None) if year.len() == 4 => Some(year.parse().ok()?),
        _ => return None,
    };
    Some((u8::try_from(month + 1).ok()?, year))
}

const CHEAPEST_DE: &[&str] = &[
    "welcher ist der billigste",
    "welches ist das billigste",
    "welcher ist der günstigste",
    "welches ist das günstigste",
    "welcher ist am günstigsten",
    "welcher davon ist der billigste",
    "welcher davon ist am günstigsten",
    "der billigste",
    "das billigste",
    "der günstigste",
    "das günstigste",
    "billigste",
    "günstigste",
];
const CHEAPEST_EN: &[&str] = &[
    "which is the cheapest",
    "which one is the cheapest",
    "which one is cheapest",
    "which of them is the cheapest",
    "the cheapest",
    "cheapest",
];
const IN_STOCK_DE: &[&str] = &[
    "nur die mit bestand",
    "nur mit bestand",
    "nur die auf lager",
    "welche davon sind auf lager",
    "welche davon haben bestand",
];
const IN_STOCK_EN: &[&str] = &[
    "only those in stock",
    "only the ones in stock",
    "only in stock",
    "only those with stock",
    "which of them are in stock",
];

/// An exact question the person can ask, in both languages, with the word stems that make
/// it relevant to what they asked.
struct Example {
    tool: &'static str,
    german: &'static str,
    english: &'static str,
    topics: &'static [&'static str],
}

const EXAMPLES: &[Example] = &[
    Example {
        tool: "bom_where_used",
        german: "Welche Artikel enthalten NM-1000?",
        english: "Which articles contain NM-1000?",
        topics: &[
            "enthält", "enthalt", "contain", "verwend", "verbau", "used", "stückl", "baugrupp",
            "assembl",
        ],
    },
    Example {
        tool: "bom_components",
        german: "Woraus besteht NM-1000?",
        english: "What is NM-1000 made of?",
        topics: &[
            "besteht",
            "stückl",
            "bestandt",
            "komponent",
            "component",
            "made",
            "consist",
            "bill",
        ],
    },
    Example {
        tool: "bom_plausibility",
        german: "Ist die Stückliste NM-1000/B plausibel?",
        english: "Is the bill of materials NM-1000/B plausible?",
        topics: &[
            "plausib",
            "stückl",
            "prüf",
            "check",
            "bill",
            "referenz",
            "reference",
        ],
    },
    Example {
        tool: "machine_workload",
        german: "Wo wird es in der Fertigung eng?",
        english: "Where does it get tight in production?",
        topics: &[
            "auslast",
            "eng",
            "maschin",
            "fertigung",
            "kapazit",
            "workload",
            "machine",
            "capacity",
            "tight",
        ],
    },
    Example {
        tool: "article_prices",
        german: "Was kostet NM-1000 bei welchem Lieferanten?",
        english: "What does NM-1000 cost at which supplier?",
        topics: &[
            "kost", "preis", "price", "cost", "teuer", "billig", "günstig", "cheap",
        ],
    },
    Example {
        tool: "bin_usage",
        german: "Haben wir noch Platz im Lager?",
        english: "Do we still have room in the warehouse?",
        topics: &[
            "platz",
            "lagerplatz",
            "voll",
            "room",
            "space",
            "full",
            "bin",
            "warehouse",
        ],
    },
    Example {
        tool: attention::TOOL,
        german: "Was steht heute an?",
        english: "What needs my attention today?",
        topics: &[
            "heute",
            "today",
            "aufgab",
            "todo",
            "wichtig",
            "attention",
            "überfällig",
            "overdue",
            "bestellung",
            "purchase",
        ],
    },
    Example {
        tool: "open_po_lines",
        german: "Was kommt morgen?",
        english: "What arrives tomorrow?",
        topics: &[
            "morgen",
            "tomorrow",
            "liefer",
            "arriv",
            "kommt",
            "kommen",
            "wareneingang",
            "bestellung",
            "purchase",
        ],
    },
    Example {
        tool: partner::TOOL,
        german: "Was ist mit Kunde K-10002 los?",
        english: "What is going on with customer K-10002?",
        topics: &[
            "kunde",
            "customer",
            "lieferant",
            "supplier",
            "zuverlässig",
            "reliab",
            "akte",
        ],
    },
    Example {
        tool: "open_quotations",
        german: "Welche Angebote sind offen?",
        english: "Which quotations are open?",
        topics: &["angebot", "quot", "offer"],
    },
    Example {
        tool: stage::AT_RISK,
        german: "Welche Aufträge sind gefährdet?",
        english: "Which orders are at risk?",
        topics: &[
            "auftr", "order", "gefähr", "risk", "problem", "blockier", "block", "kritisch",
            "brennt", "klemmt",
        ],
    },
    Example {
        tool: "article_stock",
        german: "Was haben wir auf Lager?",
        english: "What do we have in stock?",
        topics: &[
            "lager",
            "bestand",
            "stock",
            "inventory",
            "artikel",
            "article",
        ],
    },
    Example {
        tool: records::TOOL,
        german: "Wie hoch ist unser Auftragsbestand?",
        english: "What is our order backlog?",
        topics: &["auftr", "order", "summe", "total", "viel", "much"],
    },
    Example {
        tool: records::TOOL,
        german: "Wie viele Kunden haben wir?",
        english: "How many customers do we have?",
        topics: &["kunde", "customer", "viele", "many", "anzahl", "number"],
    },
    Example {
        tool: "orders_to_bill",
        german: "Was kann ich heute abrechnen?",
        english: "What can I bill today?",
        topics: &["rechn", "bill", "invoice", "geliefert", "delivered"],
    },
    Example {
        tool: "overdue_orders",
        german: "Welche Aufträge sind überfällig?",
        english: "Which orders are overdue?",
        topics: &[
            "auftr",
            "order",
            "überfällig",
            "overdue",
            "verspät",
            "late",
            "liefert",
        ],
    },
    Example {
        tool: "open_supplier_invoices",
        german: "Welche Lieferantenrechnungen sind offen?",
        english: "Which supplier invoices are open?",
        topics: &[
            "lieferantenrechn",
            "eingangsrechn",
            "supplier",
            "vendor",
            "zahl",
            "pay",
        ],
    },
    Example {
        tool: "supplier_invoices_to_check",
        german: "Welche Lieferantenrechnungen sind zu prüfen?",
        english: "Which supplier invoices are to check?",
        topics: &[
            "lieferantenrechn",
            "eingangsrechn",
            "prüf",
            "freigab",
            "check",
            "approv",
        ],
    },
    Example {
        tool: "open_invoices",
        german: "Welche Rechnungen sind offen?",
        english: "Which invoices are open?",
        topics: &["rechnung", "invoice", "zahlung", "payment", "forderung"],
    },
    Example {
        tool: "overdue_invoices",
        german: "Überfällige Rechnungen",
        english: "Overdue invoices",
        topics: &[
            "rechnung",
            "invoice",
            "überfällig",
            "overdue",
            "mahn",
            "zahlung",
            "payment",
        ],
    },
    Example {
        tool: invoices::OVERDUE,
        german: "Was ist überfällig?",
        english: "What is overdue?",
        topics: &[
            "überfällig",
            "overdue",
            "fällig",
            "due",
            "posten",
            "items",
            "mahn",
            "zahlung",
            "payment",
        ],
    },
    Example {
        tool: invoices::EXPORT,
        german: "Bereite den Export für November vor",
        english: "Prepare the export for November",
        topics: &[
            "export",
            "steuerber",
            "tax",
            "advisor",
            "buchhalt",
            "accountant",
            "buchungsstapel",
            "booking",
        ],
    },
    Example {
        tool: export::TOOL,
        german: "Exportiere alle offenen Aufträge als Excel",
        english: "Export all open orders as Excel",
        topics: &[
            "export", "excel", "csv", "xlsx", "datei", "download", "herunter", "file",
        ],
    },
    Example {
        tool: "monthly_revenue",
        german: "Umsatz diesen Monat",
        english: "Revenue this month",
        topics: &[
            "umsatz", "revenue", "monat", "month", "verkauf", "sales", "erlös",
        ],
    },
    Example {
        tool: "top_customers",
        german: "Wer sind unsere besten Kunden?",
        english: "Who are our top customers?",
        topics: &[
            "kunde", "kunden", "customer", "umsatz", "revenue", "beste", "best", "top",
        ],
    },
    Example {
        tool: "active_users",
        german: "Wie viele Benutzer haben wir?",
        english: "How many users do we have?",
        topics: &[
            "benutzer",
            "nutzer",
            "user",
            "konto",
            "account",
            "mitarbeit",
        ],
    },
    Example {
        tool: "ai_spend",
        german: "Was hat die KI gekostet?",
        english: "How much have we spent on AI?",
        topics: &[
            "ki",
            "ai",
            "assistent",
            "assistant",
            "modell",
            "model",
            "budget",
        ],
    },
];

/// Exact questions the caller may ask instead, in the person's language, about the same
/// topic as their question. None when nothing relates to it: a list of unrelated questions
/// does not help.
pub(in crate::workspace) fn examples(
    offered: &[Offered],
    question: &str,
    language: Language,
) -> Vec<&'static str> {
    // A follow-up without an earlier list needs a question that makes one.
    let question = if recognize(question).is_some_and(|lookup| lookup.follows_up()) {
        "enthalten"
    } else {
        question
    };
    let words: Vec<String> = question
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect();
    let relevant = |topic: &&str| {
        words.iter().any(|word| {
            if topic.chars().count() <= 3 {
                word == topic
            } else {
                word.starts_with(topic)
            }
        })
    };
    EXAMPLES
        .iter()
        .filter(|example| typed::find(offered, example.tool).is_some())
        .filter(|example| example.topics.iter().any(relevant))
        .map(|example| match language {
            Language::German => example.german,
            Language::English => example.english,
        })
        .take(3)
        .collect()
}

fn sku(text: &str) -> Option<String> {
    let text = text.trim();
    ((1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
    .then(|| text.to_ascii_uppercase())
}

/// `PO-00000030` or `SO-00000015`: a business number, not words of an article.
fn record_number(word: &str) -> bool {
    word.split_once('-').is_some_and(|(prefix, digits)| {
        matches!(prefix, "po" | "so" | "ao" | "sq")
            && digits.len() >= 8
            && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

/// The words of an article: letters, digits, `-` and `.`, without a leading article.
fn words(text: &str) -> Option<String> {
    let text = text.trim();
    let text = ["the ", "die ", "der ", "das ", "den "]
        .iter()
        .find_map(|article| text.strip_prefix(article))
        .unwrap_or(text)
        .trim();
    ((1..=60).contains(&text.chars().count())
        && text.split(' ').count() <= 4
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.')))
    .then(|| text.to_owned())
}

/// A simple list/count request with no other criteria: one of the `nouns`, one of the
/// `states`, and otherwise only filler words. Leave names, dates, commands and compound
/// questions to the regular routing.
fn listing(text: &str, nouns: &[(&str, Language)], states: &[&str]) -> Option<Language> {
    let mut noun = None;
    let mut state = false;
    for word in text.split_whitespace() {
        if let Some((_, language)) = nouns.iter().find(|(known, _)| *known == word) {
            noun = Some(*language);
        } else if states.contains(&word) {
            state = true;
        } else if !matches!(
            word,
            "bitte"
                | "welche"
                | "wie"
                | "viele"
                | "sind"
                | "noch"
                | "zeige"
                | "zeig"
                | "mir"
                | "alle"
                | "unsere"
                | "die"
                | "liste"
                | "auf"
                | "wir"
                | "haben"
                | "aktuell"
                | "gibt"
                | "es"
                | "derzeit"
                | "momentan"
                | "gerade"
                | "which"
                | "how"
                | "many"
                | "are"
                | "still"
                | "list"
                | "show"
                | "me"
                | "our"
                | "all"
                | "the"
                | "sales"
                | "customer"
                | "please"
                | "any"
                | "there"
                | "do"
                | "we"
                | "have"
        ) {
            return None;
        }
    }
    noun.filter(|_| state)
}

const OPEN: &[&str] = &["offen", "offene", "offenen", "open", "outstanding"];

/// Open customer quotations.
fn open_offers(text: &str) -> Option<Language> {
    listing(
        text,
        &[
            ("angebote", Language::German),
            ("verkaufsangebote", Language::German),
            ("kundenangebote", Language::German),
            ("quotations", Language::English),
            ("quotes", Language::English),
        ],
        OPEN,
    )
}

/// "Was darf ich heute abrechnen?", "Welche Aufträge sind noch nicht berechnet?", "What can I
/// bill today?": orders with something delivered that is not billed. A number, a name or a
/// month leaves the question to the regular routing.
fn orders_to_bill(text: &str) -> Option<Language> {
    const BILL: &[(&str, Language)] = &[
        ("abrechnen", Language::German),
        ("abzurechnen", Language::German),
        ("berechnen", Language::German),
        ("fakturieren", Language::German),
        ("abgerechnet", Language::German),
        ("berechnet", Language::German),
        ("in rechnung stellen", Language::German),
        ("in rechnung gestellt", Language::German),
        ("rechnungen schreiben", Language::German),
        ("rechnungen stellen", Language::German),
        ("eine rechnung schreiben", Language::German),
        ("bill", Language::English),
        ("billed", Language::English),
        ("invoice", Language::English),
        ("invoiced", Language::English),
    ];
    const DONE: &[&str] = &[
        "abgerechnet",
        "berechnet",
        "in rechnung gestellt",
        "billed",
        "invoiced",
    ];
    const FILLERS: &[&str] = &[
        "was",
        "welche",
        "aufträge",
        "auftrag",
        "kann",
        "können",
        "darf",
        "dürfen",
        "muss",
        "müssen",
        "soll",
        "ich",
        "wir",
        "heute",
        "jetzt",
        "noch",
        "alles",
        "alle",
        "offen",
        "schon",
        "bereits",
        "ist",
        "sind",
        "aber",
        "nicht",
        "geliefert",
        "geliefertes",
        "gelieferte",
        "teillieferungen",
        "erledigt",
        "leistungen",
        "oder",
        "und",
        "auch",
        "bei",
        "uns",
        "nennen",
        "zu",
        "gibt",
        "es",
        "für",
        "zeig",
        "zeige",
        "mir",
        "die",
        "bitte",
        "haben",
        "wurde",
        "wurden",
        "what",
        "which",
        "orders",
        "order",
        "can",
        "may",
        "should",
        "i",
        "we",
        "today",
        "now",
        "still",
        "is",
        "are",
        "to",
        "be",
        "not",
        "yet",
        "delivered",
        "but",
        "have",
        "show",
        "me",
        "the",
        "please",
        "do",
        "have",
        "left",
    ];
    let (phrase, language) = BILL
        .iter()
        .filter(|(phrase, _)| format!(" {text} ").contains(&format!(" {phrase} ")))
        .max_by_key(|(phrase, _)| phrase.len())?;
    let rest: Vec<&str> = text
        .split(phrase)
        .flat_map(str::split_whitespace)
        .map(|word| word.trim_matches([',', '.', '?', '!']))
        .filter(|word| !word.is_empty())
        .collect();
    let open = !DONE.contains(phrase) || rest.iter().any(|word| ["nicht", "not"].contains(word));
    let asks = rest.iter().any(|word| {
        [
            "was", "welche", "zeig", "zeige", "für", "what", "which", "show",
        ]
        .contains(word)
    });
    (open && asks && rest.iter().all(|word| FILLERS.contains(word))).then_some(*language)
}

/// Customer orders past their delivery date and not fully shipped.
fn overdue_orders(text: &str) -> Option<Language> {
    listing(
        text,
        &[
            ("aufträge", Language::German),
            ("kundenaufträge", Language::German),
            ("verkaufsaufträge", Language::German),
            ("orders", Language::English),
        ],
        &[
            "überfällig",
            "überfällige",
            "überfälligen",
            "verspätet",
            "verspätete",
            "verspäteten",
            "overdue",
            "late",
        ],
    )
}

/// Supplier invoices open for payment (`false`) or waiting to be checked (`true`).
fn supplier_invoices(text: &str) -> Option<(bool, Language)> {
    let text = text
        .replace("supplier invoices", "supplier-invoices")
        .replace("vendor invoices", "supplier-invoices")
        .replace("zu prüfen", "zu-prüfen")
        .replace("to be checked", "to-check")
        .replace("to check", "to-check")
        .replace("to review", "to-check");
    let nouns = [
        ("lieferantenrechnungen", Language::German),
        ("eingangsrechnungen", Language::German),
        ("supplier-invoices", Language::English),
    ];
    if let Some(language) = listing(
        &text,
        &nouns,
        &[OPEN, &["unbezahlt", "unbezahlte", "unpaid"]].concat(),
    ) {
        return Some((false, language));
    }
    listing(
        &text,
        &nouns,
        &[
            "zu-prüfen",
            "zu-prüfende",
            "ungeprüft",
            "ungeprüfte",
            "to-check",
            "unchecked",
        ],
    )
    .map(|language| (true, language))
}

/// Orders the board shows at risk or blocked, and the short ways to ask where it hurts.
fn orders_at_risk(text: &str) -> Option<Language> {
    match text {
        "wo brennt es"
        | "wo brennt's"
        | "wo klemmt es"
        | "wo klemmt's"
        | "wo hakt es"
        | "wo gibt es probleme"
        | "welche probleme gibt es"
        | "was läuft schief"
        | "gibt es probleme"
        | "welche teile fehlen"
        | "welche teile fehlen uns"
        | "was fehlt"
        | "was fehlt uns"
        | "fehlteile" => return Some(Language::German),
        "which parts are missing"
        | "what is missing"
        | "where are the problems"
        | "are there any problems"
        | "what is going wrong" => {
            return Some(Language::English);
        }
        _ => {}
    }
    listing(
        &text.replace("at risk", "endangered"),
        &[
            ("aufträge", Language::German),
            ("kundenaufträge", Language::German),
            ("verkaufsaufträge", Language::German),
            ("orders", Language::English),
        ],
        &[
            "gefährdet",
            "gefährdete",
            "gefährdeten",
            "kritisch",
            "kritische",
            "kritischen",
            "blockiert",
            "blockierte",
            "blockierten",
            "endangered",
            "critical",
            "blocked",
        ],
    )
}

/// "Top Kunden nach Umsatz", "Welche Kunden haben dieses Jahr den höchsten Umsatz?": only
/// invoiced revenue is revenue. The period as arguments of the tool, if one is named.
fn top_by_revenue(text: &str) -> Option<(Value, Language)> {
    const PERIODS: &[(&str, &str)] = &[
        ("diesen monat", "this_month"),
        ("this month", "this_month"),
        ("letzten monat", "last_month"),
        ("last month", "last_month"),
        ("dieses jahr", "this_year"),
        ("diesem jahr", "this_year"),
        ("this year", "this_year"),
        ("letztes jahr", "last_year"),
        ("letzten jahr", "last_year"),
        ("last year", "last_year"),
    ];
    const CUSTOMERS: &[&str] = &["kunden", "top-kunden", "customers"];
    const REVENUE: &[&str] = &[
        "umsatz",
        "umsätze",
        "umsätzen",
        "revenue",
        "umsatzstärksten",
    ];
    const RANKING: &[&str] = &[
        "top",
        "top-kunden",
        "besten",
        "größten",
        "höchsten",
        "meisten",
        "wichtigsten",
        "umsatzstärksten",
        "nach",
        "by",
        "best",
        "highest",
        "most",
        "biggest",
        "largest",
    ];
    const FILLERS: &[&str] = &[
        "wer", "sind", "unsere", "unseren", "die", "der", "den", "mit", "dem", "welche", "haben",
        "machen", "bringen", "uns", "zeige", "zeig", "mir", "bitte", "im", "in", "who", "are",
        "our", "the", "with", "which", "have", "bring", "us", "show", "me", "please",
    ];
    let mut period = json!({});
    let mut rest = text.to_owned();
    if let Some((name, key)) = PERIODS.iter().find(|(name, _)| rest.contains(name)) {
        period["period"] = json!(key);
        rest = rest.replacen(name, "", 1);
    }
    let words: Vec<&str> = rest.split_whitespace().collect();
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    if !has(CUSTOMERS) || !has(REVENUE) || !has(RANKING) {
        return None;
    }
    let known = |word: &&str| {
        [CUSTOMERS, REVENUE, RANKING, FILLERS]
            .iter()
            .any(|list| list.contains(word))
    };
    let language = if has(&["customers"]) {
        Language::English
    } else {
        Language::German
    };
    words.iter().all(known).then_some((period, language))
}

/// The first rows as "1. Customer 1.200,00 €".
fn ranking(table: &Table, value: &str, english: bool) -> String {
    let ranked = table.rows.iter().enumerate().map(|(index, row)| {
        let customer = row.get("customer").and_then(Value::as_str).unwrap_or("?");
        let value = money(row.get(value).unwrap_or(&Value::Null), english);
        format!("{}. {customer} {value}", index + 1)
    });
    ranked.collect::<Vec<_>>().join(", ")
}

/// The days the owner says its ranking covers: "from 2026-01-01 to 2026-12-24".
fn covered(table: &Table, english: bool) -> String {
    let day = |key: &str| table.query.arguments.get(key).and_then(Value::as_str);
    match (day("from"), day("until")) {
        (Some(from), Some(until)) if english => format!("from {from} to {until}"),
        (Some(from), Some(until)) => format!("vom {} bis {}", de_date(from), de_date(until)),
        _ => pick(english, "this year".into(), "dieses Jahr".into()),
    }
}

pub(in crate::workspace) fn recognize(question: &str) -> Option<Lookup> {
    let lower = question
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let text = lower.trim_end_matches(['?', '!', '.', ' ']);
    let exact = |list: &[&str]| list.contains(&text);
    let found = |question, language| Some(Lookup { question, language });
    if let Some((code, reliability, english)) = partner::recognize(text) {
        let language = if english {
            Language::English
        } else {
            Language::German
        };
        return found(Question::PartnerFile { code, reliability }, language);
    }
    if let Some((best, language)) = reliability::recognize(text) {
        return found(Question::SupplierReliability { best }, language);
    }
    if let Some((asked, english)) = export::recognize(text) {
        let language = if english {
            Language::English
        } else {
            Language::German
        };
        return found(Question::Export(asked), language);
    }
    if let Some((packages, language)) = packages::recognize(text) {
        return found(Question::Packages(packages), language);
    }
    if let Some((customer, language)) = latest::recognize(text) {
        return found(Question::LastInvoice(customer), language);
    }
    // The supplier's own spelling of the number.
    if let Some((number, language)) = difference::recognize(question) {
        return found(Question::InvoiceDifference(number), language);
    }
    if let Some((period, language)) = top_by_revenue(text) {
        return found(Question::TopCustomersByRevenue(period), language);
    }
    if let Some(language) = open_offers(text) {
        return found(Question::OpenQuotations, language);
    }
    if let Some(language) = orders_to_bill(text) {
        return found(Question::OrdersToBill, language);
    }
    if let Some(language) = overdue_orders(text) {
        return found(Question::OverdueOrders, language);
    }
    if let Some(language) = orders_at_risk(text) {
        return found(Question::OrdersAtRisk, language);
    }
    if let Some((to_check, language)) = supplier_invoices(text) {
        return found(Question::SupplierInvoices { to_check }, language);
    }
    if exact(CHEAPEST_DE) {
        return found(Question::Cheapest, Language::German);
    }
    if exact(CHEAPEST_EN) {
        return found(Question::Cheapest, Language::English);
    }
    if exact(IN_STOCK_DE) {
        return found(Question::InStock, Language::German);
    }
    if exact(IN_STOCK_EN) {
        return found(Question::InStock, Language::English);
    }
    if let Some((_, question, language)) = FIXED.iter().find(|(fixed, _, _)| *fixed == text) {
        return found(question.clone(), *language);
    }
    if let Some(lookup) = EXPORT_SHAPES.iter().find_map(|(prefix, suffix, language)| {
        let (month, year) = month(text.strip_prefix(prefix)?.strip_suffix(suffix)?)?;
        found(Question::InvoiceExport { month, year }, *language)
    }) {
        return Some(lookup);
    }
    if let Some(lookup) = PLAUSIBILITY_SHAPES
        .iter()
        .find_map(|(prefix, suffix, language)| {
            let (sku, revision) = revision_pin(text.strip_prefix(prefix)?.strip_suffix(suffix)?)?;
            found(Question::Plausibility { sku, revision }, *language)
        })
    {
        return Some(lookup);
    }
    if let Some(lookup) = COMPONENT_SHAPES
        .iter()
        .find_map(|(prefix, suffix, language)| {
            let (sku, revision) = revision_pin(text.strip_prefix(prefix)?.strip_suffix(suffix)?)?;
            // "Stückliste anlegen" names no article; an article number has a digit.
            let bare = matches!(*prefix, "stückliste " | "bill of materials ");
            if bare && !sku.bytes().any(|byte| byte.is_ascii_digit()) {
                return None;
            }
            found(Question::Components { sku, revision }, *language)
        })
    {
        return Some(lookup);
    }
    if let Some(lookup) = ARRIVAL_SHAPES
        .iter()
        .find_map(|(prefix, suffix, language)| {
            let middle = text.strip_prefix(prefix)?.strip_suffix(suffix)?;
            // A purchase or sales order number is a question about that record.
            if middle.split(' ').any(record_number)
                || !super::conversation::asked_orders(middle).is_empty()
            {
                return None;
            }
            found(Question::Arrival(words(middle)?), *language)
        })
    {
        return Some(lookup);
    }
    SHAPES
        .iter()
        .find_map(|(prefix, suffix, question, language)| {
            let middle = text.strip_prefix(prefix)?.strip_suffix(suffix)?;
            Some(Lookup {
                question: question(sku(middle)?),
                language: *language,
            })
        })
}

/// What is in stock, and any list of the business. These phrasings are wide, so the questions
/// about one record go first.
pub(in crate::workspace) fn recognize_list(question: &str) -> Option<Lookup> {
    let lower = question
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let text = lower.trim_end_matches(['?', '!', '.', ' ']);
    let found = |question, language| Some(Lookup { question, language });
    match stock::on_hand_question(text) {
        Some((None, language)) => return found(Question::Stock(None), language),
        Some((Some(what), language)) => {
            return found(Question::Stock(Some(words(what)?)), language);
        }
        None => {}
    }
    let (asked, language) = records::recognize(text)?;
    found(Question::Records(asked), language)
}

/// Answer one exact lookup with the caller's tools. Returns the answer and the result to keep
/// for the conversation.
pub(in crate::workspace) async fn answer(
    lookup: Lookup,
    previous: Option<&Table>,
    offered: &[Offered],
    owners: &Owners,
    scope: Scope,
    bearer: &HeaderValue,
) -> Result<Result<Answer, Clarification>, StatusCode> {
    let mut run = Run {
        offered,
        owners,
        scope,
        bearer,
        steps: Vec::new(),
    };
    let english = lookup.language == Language::English;
    let (text, table) = match lookup.question {
        Question::OpenQuotations => {
            let Some(table) = run.call("open_quotations", json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            (open_quotations(&table, english), table)
        }
        Question::OverdueItems => {
            let Some(table) = run.call(invoices::OVERDUE, json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            (overdue_items_text(&table, english), table)
        }
        Question::InvoiceExport { month, year } => {
            let mut arguments = json!({"month": month});
            if let Some(year) = year {
                arguments["year"] = json!(year);
            }
            let Some(table) = run.call(invoices::EXPORT, arguments).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            (invoice_export_text(&table, english), table)
        }
        Question::Export(asked) => {
            let offers = |tool: &Offered| export::offers(&tool.spec, "table", &asked);
            if !typed::find(offered, export::TOOL).is_some_and(offers) {
                return Ok(Err(Clarification::Unsupported));
            }
            let Some(table) = run.call(export::TOOL, asked).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            (export::text(&table, english), table)
        }
        Question::PartnerFile { code, reliability } => {
            let Some(table) = run.call(partner::TOOL, json!({"partner": code})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            (partner::answer(&table, &code, reliability, english), table)
        }
        Question::SupplierReliability { best } => {
            let Some(table) = run.call(reliability::TOOL, json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            (reliability::text(&table, best, english), table)
        }
        Question::OrdersToBill => {
            let Some(table) = run.call("orders_to_bill", json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            (orders_to_bill_text(&table, english), table)
        }
        Question::OverdueOrders => {
            let Some(table) = run.call("overdue_orders", json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            (overdue_orders_text(&table, english), table)
        }
        Question::OrdersAtRisk => {
            let Some(mut table) = run.call(stage::AT_RISK, json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            stage::present(&mut table.rows, !english);
            let mut text = orders_at_risk_text(&table, english);
            if let Some(number) = table.texts("order_number").first() {
                text.push_str(&pick(
                    english,
                    format!(" For the parts ask, for example, “What is missing for {number}?”."),
                    format!(" Für die Teile frag zum Beispiel „Was fehlt für {number}?“."),
                ));
            }
            (text, table)
        }
        Question::Records(asked) => {
            let offers = |tool: &Offered| export::offers(&tool.spec, "list", &asked);
            if !typed::find(offered, records::TOOL).is_some_and(offers) {
                return Ok(Err(Clarification::Unsupported));
            }
            let Some(table) = run.call(records::TOOL, asked).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            (records::text(&table, english), table)
        }
        Question::Stock(what) => {
            let Some(found) = run.stock(what.as_deref(), english).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            found
        }
        Question::SupplierInvoices { to_check } => {
            let tool = if to_check {
                "supplier_invoices_to_check"
            } else {
                "open_supplier_invoices"
            };
            let Some(table) = run.call(tool, json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            (supplier_invoices_text(&table, to_check, english), table)
        }
        Question::WhereUsed(sku) => {
            let Some(table) = run.call("bom_where_used", json!({"sku": sku})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let text = if table.rows.is_empty() {
                pick(
                    english,
                    format!("No released bill of materials contains {sku}."),
                    format!("Keine freigegebene Stückliste enthält {sku}."),
                )
            } else {
                let count = articles(&table).len();
                let (contain, enthalten) = if count == 1 {
                    ("article contains", "enthält")
                } else {
                    ("articles contain", "enthalten")
                };
                pick(
                    english,
                    format!("{count} {contain} {sku}: {}.", list(&table, english)),
                    format!(
                        "{count} Artikel {enthalten} {sku}: {}.",
                        list(&table, english)
                    ),
                )
            };
            (text, table)
        }
        Question::Plausibility { sku, revision } => {
            let Some((refusal, table)) = run
                .bill_of_materials("bom_plausibility", &sku, revision.as_deref(), english)
                .await?
            else {
                return Ok(Err(Clarification::Unsupported));
            };
            let subject = subject(&sku, revision.as_deref());
            let text = refusal.unwrap_or_else(|| plausibility_text(&table, &subject, english));
            (text, table)
        }
        Question::Components { sku, revision } => {
            let Some((refusal, table)) = run
                .bill_of_materials("bom_components", &sku, revision.as_deref(), english)
                .await?
            else {
                return Ok(Err(Clarification::Unsupported));
            };
            let subject = subject(&sku, revision.as_deref());
            let text = refusal.unwrap_or_else(|| {
                pick(
                    english,
                    format!("{subject} consists of {}.", list(&table, english)),
                    format!("{subject} besteht aus {}.", list(&table, english)),
                )
            });
            (text, table)
        }
        Question::Prices(sku) => {
            let Some(table) = run.call("article_prices", json!({"sku": sku})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let text = match table.rows.first() {
                Some(row) => prices(row, sees_purchase_prices(&table), english),
                None => pick(
                    english,
                    format!("There is no article {sku}."),
                    format!("Es gibt keinen Artikel {sku}."),
                ),
            };
            (text, table)
        }
        Question::Cheapest => {
            let Some(previous) = previous.filter(|table| !table.texts("sku").is_empty()) else {
                return Ok(Err(Clarification::FollowUp));
            };
            let skus: Vec<String> = previous.texts("sku").into_iter().take(100).collect();
            let sort = if previous.query.tool == "article_prices" && sees_purchase_prices(previous)
            {
                "purchase_price"
            } else {
                "sales_price"
            };
            let arguments = json!({"skus": skus, "sort": sort, "limit": 1});
            let Some(table) = run.call("article_search", arguments).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let cheapest = table.rows.first().filter(|row| row.contains_key(sort));
            let text = match cheapest {
                Some(row) => {
                    let vat = if sort == "sales_price" {
                        sales_vat(row, english)
                    } else {
                        ""
                    };
                    pick(
                        english,
                        format!(
                            "The cheapest is {} at {}{vat}.",
                            label(row),
                            money(&row[sort], true)
                        ),
                        format!(
                            "Am günstigsten ist {} mit {}{vat}.",
                            label(row),
                            money(&row[sort], false)
                        ),
                    )
                }
                None if sort == "sales_price" => pick(
                    english,
                    "None of them has a sales price.".to_owned(),
                    "Keiner davon hat einen Verkaufspreis.".to_owned(),
                ),
                None => pick(
                    english,
                    "None of them has a purchase price.".to_owned(),
                    "Keiner davon hat einen Einkaufspreis.".to_owned(),
                ),
            };
            (text, table)
        }
        Question::BinUsage => {
            let Some(table) = run.call("bin_usage", json!({"limit": 100})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let mut known = 0;
            let mut room = 0;
            for row in &table.rows {
                let count = |key: &str| row.get(key)?.get("value")?.as_str()?.parse::<u64>().ok();
                if let Some((used, capacity)) = count("used").zip(count("capacity")) {
                    known += 1;
                    room += usize::from(used < capacity);
                }
            }
            let unset = table.rows.len() - known;
            let text = if table.total == 0 {
                pick(
                    english,
                    "There are no active bins.".into(),
                    "Es gibt keine aktiven Lagerplätze.".into(),
                )
            } else if known == 0 {
                pick(
                    english,
                    "No capacity set. I cannot tell how much room is left.".into(),
                    "Ohne Kapazitätsangaben lässt sich der freie Platz nicht bestimmen.".into(),
                )
            } else {
                pick(
                    english,
                    format!(
                        "Bins shown with room left: {room} of {known} with known capacity. No capacity set: {unset}."
                    ),
                    format!(
                        "Von den angezeigten Lagerplätzen mit Kapazität haben {room} von {known} noch Platz. Ohne Kapazitätsangabe: {unset}."
                    ),
                )
            };
            (text, table)
        }
        Question::InStock => {
            let Some(previous) = previous.filter(|table| !table.texts("sku").is_empty()) else {
                return Ok(Err(Clarification::FollowUp));
            };
            let skus: Vec<String> = previous.texts("sku").into_iter().take(50).collect();
            let arguments = json!({"skus": skus, "in_stock": true});
            let Some(stock) = run.call("article_stock", arguments).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let table = in_stock(previous, stock);
            let text = if table.rows.is_empty() {
                pick(
                    english,
                    "None of them is in stock.".to_owned(),
                    "Keiner davon hat Bestand.".to_owned(),
                )
            } else {
                let items: Vec<String> = table
                    .rows
                    .iter()
                    .map(|row| format!("{} ({})", label(row), pieces(&row["on_hand"], english)))
                    .collect();
                pick(
                    english,
                    format!(
                        "{} of them are in stock: {}.",
                        table.rows.len(),
                        items.join(", ")
                    ),
                    format!(
                        "{} davon haben Bestand: {}.",
                        table.rows.len(),
                        items.join(", ")
                    ),
                )
            };
            (text, table)
        }
        // The workspace answers it from the start page.
        Question::AttentionToday => return Ok(Err(Clarification::Unsupported)),
        Question::ArrivingTomorrow => {
            let Some(table) = run
                .call("open_po_lines", json!({"when": "tomorrow", "limit": 50}))
                .await?
            else {
                return Ok(Err(Clarification::Unsupported));
            };
            let text = if table.rows.is_empty() {
                pick(
                    english,
                    "Nothing on order is due tomorrow.".to_owned(),
                    "Morgen ist nichts Bestelltes fällig.".to_owned(),
                )
            } else {
                pick(
                    english,
                    format!("Due tomorrow: {}.", arrivals(&table, false, english)),
                    format!("Morgen fällig: {}.", arrivals(&table, false, english)),
                )
            };
            (text, table)
        }
        Question::Arrival(words) => {
            // "Magnetventile" are ordered as "Magnetventil": the first form that finds a line.
            let forms = records::forms(&words);
            let mut table = None;
            for form in &forms {
                let asked = json!({"text": form, "limit": 50});
                let Some(found) = run.call("open_po_lines", asked).await? else {
                    return Ok(Err(Clarification::Unsupported));
                };
                let done = !found.rows.is_empty();
                table = Some(found);
                if done {
                    break;
                }
            }
            let Some(table) = table else {
                return Ok(Err(Clarification::Unsupported));
            };
            // Nothing on order: say whether there is such an article at all.
            let mut known = None;
            for form in forms.iter().filter(|_| table.rows.is_empty()) {
                let asked = json!({"name_contains": form, "limit": 10});
                known = run
                    .call("article_search", asked)
                    .await?
                    .filter(|known| !known.rows.is_empty());
                if known.is_some() {
                    break;
                }
            }
            let text = if let Some(known) = known {
                let (count, list) = (known.total, list(&known, english));
                pick(
                    english,
                    format!(
                        "Nothing is on order for “{words}”. Articles of that name ({count}): {list}."
                    ),
                    format!(
                        "Zu „{words}“ ist nichts bestellt. Artikel dieses Namens ({count}): {list}."
                    ),
                )
            } else if table.rows.is_empty() {
                pick(
                    english,
                    format!("No open purchase order line matches \"{words}\"."),
                    format!("Keine offene Bestellposition passt zu \"{words}\"."),
                )
            } else {
                pick(
                    english,
                    format!("Still to come: {}.", arrivals(&table, true, english)),
                    format!("Noch offen: {}.", arrivals(&table, true, english)),
                )
            };
            (text, table)
        }
        Question::Invoices { overdue } => {
            let tool = if overdue {
                "overdue_invoices"
            } else {
                "open_invoices"
            };
            let Some(table) = run.call(tool, json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let label = match (english, overdue) {
                (true, true) => "Overdue invoices",
                (true, false) => "Open invoices",
                (false, true) => "Überfällige Rechnungen",
                (false, false) => "Offene Rechnungen",
            };
            let mut text = format!("{label}: {}.", table.total);
            for row in table.rows.iter().take(5) {
                let hint = match (row.get("status").and_then(Value::as_str), english) {
                    (Some("overdue"), true) => "overdue since",
                    (Some("overdue"), false) => "überfällig, fällig am",
                    (_, true) => "due",
                    (_, false) => "fällig am",
                };
                let field = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("?");
                let due = field("due_date");
                text.push_str(&format!(
                    " {} · {}: {}, {hint} {}.",
                    field("invoice_number"),
                    field("customer"),
                    money(row.get("remaining").unwrap_or(&Value::Null), english),
                    pick(english, due.to_owned(), de_date(due))
                ));
            }
            if table.total > 5 {
                text.push_str(&format!(" +{}", table.total - 5));
            }
            (text, table)
        }
        Question::MonthlyRevenue => {
            let Some(table) = run.call("monthly_revenue", json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let net = table
                .rows
                .first()
                .and_then(|row| row.get("net"))
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            let amount = money(net, english);
            let mut said = pick(
                english,
                format!("Net revenue invoiced this month: {amount}."),
                format!("Nettoumsatz aus Rechnungen dieses Monats: {amount}."),
            );
            let before = |key| table.rows.first().and_then(|row| row.get(key));
            if let (Some(to_date), Some(previous)) =
                (before("previous_to_date"), before("previous"))
            {
                let (to_date, previous) = (money(to_date, english), money(previous, english));
                said.push_str(&pick(
                    english,
                    format!(" Last month up to the same day: {to_date}, in total {previous}."),
                    format!(" Im Vormonat bis zum gleichen Tag: {to_date}, insgesamt {previous}."),
                ));
            }
            (said, table)
        }
        Question::TopCustomers => {
            let Some(table) = run.call("top_customers", json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let days = covered(&table, english);
            let text = if table.rows.is_empty() {
                pick(
                    english,
                    format!("No order was confirmed {days}."),
                    format!("Es wurde {days} kein Auftrag bestätigt."),
                )
            } else {
                let ranked = ranking(&table, "order_value", english);
                pick(
                    english,
                    format!(
                        "By order value (net, orders confirmed {days}, not invoiced revenue): {ranked}."
                    ),
                    format!(
                        "Nach Auftragswert (netto, {days} bestätigte Aufträge, nicht fakturierter Umsatz): {ranked}."
                    ),
                )
            };
            (text, table)
        }
        Question::TopCustomersByRevenue(period) => {
            let Some(table) = run.call("top_customers_by_revenue", period).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let days = covered(&table, english);
            let text = if table.rows.is_empty() {
                pick(
                    english,
                    format!("Nothing was invoiced {days}."),
                    format!("Es wurde {days} nichts in Rechnung gestellt."),
                )
            } else {
                let ranked = ranking(&table, "revenue", english);
                pick(
                    english,
                    format!(
                        "By invoiced revenue (net, invoices issued {days}, less cancelled ones): {ranked}."
                    ),
                    format!(
                        "Nach fakturiertem Umsatz (netto, {days} ausgestellte Rechnungen abzüglich Stornos): {ranked}."
                    ),
                )
            };
            (text, table)
        }
        Question::Packages(asked) => {
            let skus: Vec<&str> = asked.contents.iter().map(|(sku, _)| sku.as_str()).collect();
            let skus = json!({"skus": skus});
            let Some(stock) = run.call("article_stock", skus.clone()).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            // An article without stock and a number nobody has look the same in Inventory.
            let found = stock.texts("sku");
            let held = |(sku, _): &(String, u32)| found.iter().any(|known| known == sku);
            let known = if !asked.contents.iter().all(held) {
                run.call("article_search", skus).await?
            } else {
                None
            };
            let text = packages::text(&asked, &stock, known.as_ref(), english)
                .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
            (text, stock)
        }
        Question::LastInvoice(code) => {
            let customers = json!({"list": "customers", "contains": code, "limit": 5});
            let invoices = json!({"list": "invoices", "first": "newest", "limit": 10});
            let offers = |asked: &Value| {
                typed::find(offered, records::TOOL)
                    .is_some_and(|tool| export::offers(&tool.spec, "list", asked))
            };
            if !offers(&customers) || !offers(&invoices) {
                return Ok(Err(Clarification::Unsupported));
            }
            let Some(customers) = run.call(records::TOOL, customers).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let is_code = |row: &&Map<String, Value>| text_of(row, "code") == code;
            let Some(name) = customers
                .rows
                .iter()
                .find(is_code)
                .map(|row| text_of(row, "name"))
            else {
                let text = pick(
                    english,
                    format!("There is no customer {code} that you may see."),
                    format!("Es gibt keinen Kunden {code}, den du sehen darfst."),
                );
                return Ok(Ok(run.finish(text, customers)));
            };
            let mut asked = invoices;
            asked["contains"] = json!(name);
            asked["language"] = json!(if english { "en" } else { "de" });
            let Some(mut invoices) = run.call(records::TOOL, asked).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            // "Muster" also occurs in "Mustermann".
            invoices.rows.retain(|row| text_of(row, "customer") == name);
            let open = run.call("open_invoices", json!({"customer": code})).await?;
            let text = latest::text(&name, &invoices, open.as_ref(), english);
            (text, invoices)
        }
        Question::InvoiceDifference(number) => {
            let asked = json!({"number": number});
            let Some(table) = run.call("supplier_invoice_by_number", asked).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            (difference::text(&table, &number, english), table)
        }
        Question::Users => {
            let Some(table) = run.call("active_users", json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let names: Vec<&str> = table
                .rows
                .iter()
                .filter_map(|row| row.get("name").or(row.get("username"))?.as_str())
                .collect();
            let text = pick(
                english,
                format!("{} active users: {}.", table.total, names.join(", ")),
                format!("{} aktive Benutzer: {}.", table.total, names.join(", ")),
            );
            (text, table)
        }
        Question::AiSpend => {
            let Some(table) = run.call("ai_spend", json!({})).await? else {
                return Ok(Err(Clarification::Unsupported));
            };
            let Some(row) = table.rows.first() else {
                return Ok(Err(Clarification::Unsupported));
            };
            let month = row.get("month").and_then(Value::as_str).unwrap_or("?");
            let spent = money(&row["spent"], english);
            let text = match row.get("limit") {
                Some(limit) => pick(
                    english,
                    format!(
                        "In {month} the AI has cost {spent} of {}.",
                        money(limit, true)
                    ),
                    format!(
                        "Im {month} hat die KI {spent} von {} gekostet.",
                        money(limit, false)
                    ),
                ),
                None => pick(
                    english,
                    format!("In {month} the AI has cost {spent}."),
                    format!("Im {month} hat die KI {spent} gekostet."),
                ),
            };
            (text, table)
        }
    };
    Ok(Ok(run.finish(text, table)))
}

/// The count and the newest few open quotations; the result table holds the rest.
fn open_quotations(table: &Table, english: bool) -> String {
    const SHOWN: usize = 5;
    let total = table.total;
    if total == 0 {
        return pick(
            english,
            "There are no open sales quotations.".to_owned(),
            "Es gibt keine offenen Verkaufsangebote.".to_owned(),
        );
    }
    let mut text = pick(
        english,
        format!("Open sales quotations: {total}."),
        format!("Offene Verkaufsangebote: {total}."),
    );
    let field = |row: &Map<String, Value>, key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_owned()
    };
    let shown: Vec<String> = table
        .rows
        .iter()
        .take(SHOWN)
        .map(|row| {
            let mut item = field(row, "quotation_number");
            let mut details = Vec::new();
            if row.contains_key("customer") {
                details.push(field(row, "customer"));
            }
            if let Some(total) = row.get("total") {
                let total = money(total, english);
                details.push(pick(
                    english,
                    format!("{total} net"),
                    format!("{total} netto"),
                ));
            }
            if row.contains_key("valid_until") {
                let until = field(row, "valid_until");
                details.push(pick(
                    english,
                    format!("valid until {until}"),
                    format!("gültig bis {}", de_date(&until)),
                ));
            }
            if !details.is_empty() {
                item.push_str(&format!(" ({})", details.join(", ")));
            }
            item
        })
        .collect();
    if !shown.is_empty() {
        text.push_str(&pick(
            english,
            " Newest: ".to_owned(),
            " Neueste: ".to_owned(),
        ));
        text.push_str(&shown.join("; "));
        let more = usize::try_from(total)
            .unwrap_or(usize::MAX)
            .saturating_sub(shown.len());
        if more > 0 {
            text.push_str(&pick(
                english,
                format!("; and {more} more"),
                format!("; und {more} weitere"),
            ));
        }
        text.push('.');
    }
    text
}

/// The count, and the first row as `item` describes it.
fn bounded_summary(
    table: &Table,
    english: bool,
    (none_en, none_de): (&str, &str),
    (head_en, head_de): (&str, &str),
    (first_en, first_de): (&str, &str),
    item: impl Fn(&Map<String, Value>) -> String,
) -> String {
    let total = table.total;
    if total == 0 {
        return pick(english, none_en.to_owned(), none_de.to_owned());
    }
    let mut text = pick(
        english,
        format!("{head_en}: {total}."),
        format!("{head_de}: {total}."),
    );
    // The rows are in the table below; a sentence names the first and does not repeat them.
    let shown: Vec<String> = table
        .rows
        .iter()
        .take(if total <= 2 { 2 } else { 1 })
        .map(item)
        .collect();
    if !shown.is_empty() {
        text.push_str(&pick(
            english,
            format!(" {first_en}: "),
            format!(" {first_de}: "),
        ));
        text.push_str(&shown.join("; "));
        text.push('.');
    }
    text
}

fn text_of(row: &Map<String, Value>, key: &str) -> String {
    match row.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => "?".to_owned(),
    }
}

fn days_overdue(row: &Map<String, Value>, english: bool) -> String {
    match row.get("days_overdue").and_then(Value::as_u64) {
        Some(count) => {
            let (en, de) = days(count);
            pick(english, en, de)
        }
        None => "?".to_owned(),
    }
}

/// The count and the order or recurring invoice waiting longest.
fn orders_to_bill_text(table: &Table, english: bool) -> String {
    bounded_summary(
        table,
        english,
        (
            "Everything delivered is billed.",
            "Alles, was geliefert ist, ist auch berechnet.",
        ),
        ("You can bill now", "Das kannst du abrechnen"),
        ("Waiting longest", "Am längsten wartet"),
        |row| {
            let since = text_of(row, "delivered_since");
            if let Some(title) = row.get("recurring_invoice").and_then(Value::as_str) {
                let due = pick(
                    english,
                    format!("due since {since}"),
                    format!("fällig seit {}", de_date(&since)),
                );
                return format!("{title} ({}, {due})", text_of(row, "customer"));
            }
            let partly = row.get("more_to_deliver").and_then(Value::as_str) == Some("true");
            let details = pick(
                english,
                format!(
                    "delivered since {since}{}",
                    if partly { ", more to deliver" } else { "" }
                ),
                format!(
                    "geliefert seit {}{}",
                    de_date(&since),
                    if partly { ", Rest folgt noch" } else { "" }
                ),
            );
            format!(
                "{} ({}, {details})",
                text_of(row, "order_number"),
                text_of(row, "customer")
            )
        },
    )
}

/// The count and the most overdue orders.
fn overdue_orders_text(table: &Table, english: bool) -> String {
    bounded_summary(
        table,
        english,
        ("No sales order is overdue.", "Kein Auftrag ist überfällig."),
        ("Overdue sales orders", "Überfällige Aufträge"),
        ("Most overdue", "Am längsten überfällig"),
        |row| {
            let shipping = match (row.get("shipping").and_then(Value::as_str), english) {
                (Some("partly_shipped"), true) => "partly shipped",
                (Some("partly_shipped"), false) => "teilweise geliefert",
                (_, true) => "not shipped",
                (_, false) => "nicht geliefert",
            };
            let date = text_of(row, "delivery_date");
            let late = days_overdue(row, english);
            let details = pick(
                english,
                format!("due {date}, {late} late, {shipping}"),
                format!(
                    "Liefertermin {}, {late} überfällig, {shipping}",
                    de_date(&date)
                ),
            );
            format!(
                "{} ({}, {details})",
                text_of(row, "order_number"),
                text_of(row, "customer")
            )
        },
    )
}

/// The count and the most urgent orders at risk, each with its reason.
fn orders_at_risk_text(table: &Table, english: bool) -> String {
    bounded_summary(
        table,
        english,
        (
            "No order is at risk or blocked.",
            "Kein Auftrag ist gefährdet oder blockiert.",
        ),
        (
            "Orders at risk or blocked",
            "Gefährdete oder blockierte Aufträge",
        ),
        ("Most urgent", "Am dringendsten"),
        |row| {
            let mut said = format!(
                "{} ({}, {})",
                text_of(row, "order_number"),
                text_of(row, "customer"),
                text_of(row, "status")
            );
            if row.contains_key("reason") {
                said.push_str(&format!(": {}", text_of(row, "reason")));
            }
            said
        },
    )
}

/// The count and the first open or to-be-checked supplier invoices.
fn supplier_invoices_text(table: &Table, to_check: bool, english: bool) -> String {
    let (none, head, first) = if to_check {
        (
            (
                "No supplier invoice is waiting to be checked.",
                "Keine Lieferantenrechnung wartet auf Prüfung.",
            ),
            (
                "Supplier invoices to check",
                "Zu prüfende Lieferantenrechnungen",
            ),
            ("Waiting longest", "Am längsten wartend"),
        )
    } else {
        (
            (
                "There are no open supplier invoices.",
                "Es gibt keine offenen Lieferantenrechnungen.",
            ),
            ("Open supplier invoices", "Offene Lieferantenrechnungen"),
            ("Due first", "Zuerst fällig"),
        )
    };
    bounded_summary(table, english, none, head, first, |row| {
        let mut details = vec![text_of(row, "supplier")];
        if let Some(amount) = row.get("open_amount").or_else(|| row.get("total")) {
            details.push(money(amount, english));
        }
        let state = row.get("status").and_then(Value::as_str);
        details.push(match (state, english) {
            (Some("overdue"), true) => format!("overdue since {}", text_of(row, "due_date")),
            (Some("overdue"), false) => {
                format!("überfällig seit {}", de_date(&text_of(row, "due_date")))
            }
            (Some("open"), true) if row.contains_key("due_date") => {
                format!("due {}", text_of(row, "due_date"))
            }
            (Some("open"), false) if row.contains_key("due_date") => {
                format!("fällig am {}", de_date(&text_of(row, "due_date")))
            }
            (Some("open"), true) => "no due date".to_owned(),
            (Some("open"), false) => "ohne Fälligkeit".to_owned(),
            (Some("exception"), true) => "with deviations".to_owned(),
            (Some("exception"), false) => "mit Abweichungen".to_owned(),
            (_, true) => "ready for approval".to_owned(),
            (_, false) => "freigabebereit".to_owned(),
        });
        format!(
            "{} ({})",
            text_of(row, "invoice_number"),
            details.join(", ")
        )
    })
}

/// Each side's count and its first rows. The table lists up to 50 of each side.
fn overdue_items_text(table: &Table, english: bool) -> String {
    const SHOWN: usize = 5;
    let mut parts = Vec::new();
    for (kind, head_en, head_de) in [
        (
            "customer_invoice",
            "Overdue customer invoices",
            "Überfällige Kundenrechnungen",
        ),
        (
            "supplier_invoice",
            "Supplier invoices overdue or due within 7 days",
            "Lieferantenrechnungen überfällig oder in 7 Tagen fällig",
        ),
    ] {
        let rows: Vec<_> = table
            .rows
            .iter()
            .filter(|row| row.get("kind").and_then(Value::as_str) == Some(kind))
            .collect();
        if rows.is_empty() {
            continue;
        }
        let items: Vec<String> = rows
            .iter()
            .take(SHOWN)
            .map(|row| {
                let due = text_of(row, "due_date");
                let state = match (row.get("status").and_then(Value::as_str), english) {
                    (Some("overdue"), true) => {
                        format!("due {due}, {} overdue", days_overdue(row, english))
                    }
                    (Some("overdue"), false) => {
                        format!(
                            "fällig am {}, {} überfällig",
                            de_date(&due),
                            days_overdue(row, english)
                        )
                    }
                    (_, true) => format!("due {due}"),
                    (_, false) => format!("fällig am {}", de_date(&due)),
                };
                format!(
                    "{} ({}, {}, {state})",
                    text_of(row, "invoice_number"),
                    text_of(row, "partner"),
                    money(row.get("open_amount").unwrap_or(&Value::Null), english)
                )
            })
            .collect();
        let mut part = format!(
            "{}: {}. {}",
            pick(english, head_en.to_owned(), head_de.to_owned()),
            rows.len(),
            items.join("; ")
        );
        if rows.len() > SHOWN {
            part.push_str(&pick(
                english,
                format!("; and {} more", rows.len() - SHOWN),
                format!("; und {} weitere", rows.len() - SHOWN),
            ));
        }
        part.push('.');
        parts.push(part);
    }
    if parts.is_empty() {
        return pick(
            english,
            "Nothing is overdue, and no supplier invoice is due within 7 days.".to_owned(),
            "Nichts ist überfällig, und keine Lieferantenrechnung ist in 7 Tagen fällig."
                .to_owned(),
        );
    }
    if table.total > table.rows.len() as u64 {
        parts.push(pick(
            english,
            format!(
                "Only the first 50 of each are listed ({} in all).",
                table.total
            ),
            format!(
                "Nur die ersten 50 je Seite sind aufgeführt ({} insgesamt).",
                table.total
            ),
        ));
    }
    parts.join(" ")
}

/// The period and, per side, the downloads of its export or how to start one.
fn invoice_export_text(table: &Table, english: bool) -> String {
    let Some(first) = table.rows.first() else {
        let argument = |key: &str| table.query.arguments.get(key).and_then(Value::as_u64);
        let (month, year) = (argument("month").unwrap_or(0), argument("year"));
        let month = format!(
            "{month:02}{}",
            year.map(|year| format!("/{year}")).unwrap_or_default()
        );
        return pick(
            english,
            format!("The month {month} has not begun yet; there is nothing to export."),
            format!("Der Monat {month} hat noch nicht begonnen; es gibt nichts zu exportieren."),
        );
    };
    let (from, to) = (text_of(first, "from"), text_of(first, "to"));
    let mut text = pick(
        english,
        format!("Export for the tax advisor, {from} to {to}."),
        format!("Export für den Steuerberater, {from} bis {to}."),
    );
    for row in &table.rows {
        let side = match (row.get("invoices").and_then(Value::as_str), english) {
            (Some("customer_invoices"), true) => "Customer invoices",
            (Some("customer_invoices"), false) => "Ausgangsrechnungen",
            (_, true) => "Supplier invoices",
            (_, false) => "Eingangsrechnungen",
        };
        let state = match (row.get("status").and_then(Value::as_str), english) {
            (Some("exported"), true) => format!(
                "exported on {} ({} invoices); booking batch {}, documents {}",
                text_of(row, "exported_at"),
                text_of(row, "invoice_count"),
                text_of(row, "booking_batch"),
                text_of(row, "archive")
            ),
            (Some("exported"), false) => format!(
                "exportiert am {} ({} Rechnungen); Buchungsstapel {}, Belege {}",
                text_of(row, "exported_at"),
                text_of(row, "invoice_count"),
                text_of(row, "booking_batch"),
                text_of(row, "archive")
            ),
            (Some("partly_exported"), true) => format!(
                "partly exported before; start the export with POST {}, it asks whether to skip or \
                 repeat the invoices already exported",
                text_of(row, "start")
            ),
            (Some("partly_exported"), false) => format!(
                "teilweise schon exportiert; Export starten mit POST {}, dabei wird gefragt, ob \
                 bereits exportierte Rechnungen übersprungen oder wiederholt werden",
                text_of(row, "start")
            ),
            (_, true) => format!(
                "not exported yet; start the export with POST {}",
                text_of(row, "start")
            ),
            (_, false) => format!(
                "noch nicht exportiert; Export starten mit POST {}",
                text_of(row, "start")
            ),
        };
        text.push_str(&format!(" {side}: {state}."));
    }
    text
}

struct Run<'a> {
    offered: &'a [Offered],
    owners: &'a Owners,
    scope: Scope,
    bearer: &'a HeaderValue,
    steps: Vec<Step>,
}

impl Run<'_> {
    fn finish(self, text: String, table: Table) -> Answer {
        let sources = if table.query.tool == invoices::OVERDUE {
            tools::open_items(&table)
        } else {
            Vec::new()
        };
        Answer {
            answer: Some(one_period(text)),
            grounding: Grounding::Verified,
            sources,
            steps: self.steps,
            missing_permissions: Vec::new(),
            candidates: Vec::new(),
            proposal: None,
            prepared: None,
            next: None,
            read: Default::default(),
            result: Some(table),
            customer_text: None,
            usage: Usage::default(),
        }
    }

    /// Run a tool the caller may use; `None` when no owner offers it to the caller.
    async fn call(&mut self, name: &str, arguments: Value) -> Result<Option<Table>, StatusCode> {
        let Some(tool) = typed::find(self.offered, name) else {
            return Ok(None);
        };
        let table = typed::run(self.owners, tool, &arguments, self.scope, self.bearer).await?;
        self.steps.push(step(self.steps.len() + 1, tool, &table));
        Ok(Some(table))
    }

    /// What a tool says about the released bill of materials of an article; a text and no rows
    /// when there is none, or several apply and the question named no revision.
    async fn bill_of_materials(
        &mut self,
        name: &str,
        sku: &str,
        revision: Option<&str>,
        english: bool,
    ) -> Result<Option<(Option<String>, Table)>, StatusCode> {
        let Some(tool) = typed::find(self.offered, name) else {
            return Ok(None);
        };
        let mut arguments = json!({"sku": sku});
        if let Some(revision) = revision {
            arguments["revision"] = json!(revision);
        }
        let found =
            typed::find_and_run(self.owners, tool, &arguments, self.scope, self.bearer).await;
        let subject = subject(sku, revision);
        let (refusal, table) = match found {
            Ok(Some(table)) => (None, Some(table)),
            Ok(None) => (
                Some(pick(
                    english,
                    format!("There is no released bill of materials for {subject}."),
                    format!("Für {subject} gibt es keine freigegebene Stückliste."),
                )),
                None,
            ),
            Err(StatusCode::CONFLICT) => (
                Some(pick(
                    english,
                    format!(
                        "Several released revisions of {sku} apply. Name one in the question, for example {sku}/A."
                    ),
                    format!(
                        "Von {sku} gelten mehrere freigegebene Revisionen. Nenne eine in der Frage, zum Beispiel {sku}/A."
                    ),
                )),
                None,
            ),
            Err(status) => return Err(status),
        };
        let table = table.unwrap_or_else(|| {
            let arguments = tool.spec.arguments(&arguments).unwrap_or_default();
            Table::new(&tool.spec, arguments, Vec::new(), 0)
        });
        self.steps.push(step(self.steps.len() + 1, tool, &table));
        Ok(Some((refusal, table)))
    }

    /// What is in stock, with the names Master Data has for it.
    async fn stock(
        &mut self,
        what: Option<&str>,
        english: bool,
    ) -> Result<Option<(String, Table)>, StatusCode> {
        const SHOWN: usize = 50;
        let named = |mut table: Table| {
            table
                .columns
                .retain(|column| matches!(column.key.as_str(), "sku" | "name"));
            table
        };
        let Some(what) = what else {
            let everything = json!({"limit": SHOWN});
            let Some(stock) = self.call("article_stock", everything).await? else {
                return Ok(None);
            };
            let total = stock.total;
            let skus = json!({"skus": stock.texts("sku"), "limit": SHOWN});
            let mut table = stock;
            if !table.rows.is_empty()
                && let Some(articles) = self.call("article_search", skus).await?
                && !articles.rows.is_empty()
            {
                table = in_stock(&named(articles), table);
                table.total = total;
            }
            let shown = table.rows.len();
            let mut text = match (total, english) {
                (0, true) => "Nothing is in stock.".to_owned(),
                (0, false) => "Es ist nichts auf Lager.".to_owned(),
                (_, true) => format!("{total} articles are in stock."),
                (_, false) => format!("{total} Artikel sind auf Lager."),
            };
            if (shown as u64) < total {
                text.push_str(&pick(
                    english,
                    format!(" The first {shown} are in the table."),
                    format!(" Die ersten {shown} stehen in der Tabelle."),
                ));
            }
            return Ok(Some((text, table)));
        };
        // A part of the name finds "Drehstrommotor" for "motoren"; else the ranked search,
        // which also knows article numbers and forgives typing errors.
        let part = json!({"name_contains": records::singular(what), "limit": SHOWN});
        let Some(mut articles) = self.call("article_search", part).await? else {
            return Ok(None);
        };
        if articles.rows.is_empty() {
            let search = json!({"text": what, "limit": SHOWN});
            let Some(found) = self.call("article_search", search).await? else {
                return Ok(None);
            };
            articles = found;
        }
        if articles.rows.is_empty() {
            let text = pick(
                english,
                format!("No article matches “{what}”."),
                format!("Kein Artikel passt zu „{what}“."),
            );
            return Ok(Some((text, named(articles))));
        }
        let known = articles.total;
        let skus = json!({"skus": articles.texts("sku"), "in_stock": true});
        let Some(stock) = self.call("article_stock", skus).await? else {
            return Ok(None);
        };
        let table = in_stock(&named(articles), stock);
        let text = if table.rows.is_empty() {
            pick(
                english,
                format!("No: {known} articles match “{what}”, none of them is in stock."),
                format!("Nein: Zu „{what}“ gibt es {known} Artikel, keiner davon ist auf Lager."),
            )
        } else {
            bounded_summary(
                &table,
                english,
                ("", ""),
                (
                    &format!("In stock for “{what}”, articles"),
                    &format!("Auf Lager zu „{what}“, Artikel"),
                ),
                ("For example", "Zum Beispiel"),
                |row| format!("{} ({})", label(row), pieces(&row["on_hand"], english)),
            )
        };
        Ok(Some((text, table)))
    }
}

const MAX_LISTED: usize = 30;
const MAX_LIST_BYTES: usize = 13_000;

pub(super) fn step(number: usize, tool: &Offered, table: &Table) -> Step {
    let data = serde_json::to_value(table).unwrap_or_default();
    // A list of one kind, such as all motors, is seen in full if it is not too long.
    let (data, data_truncated) = match compact_to(&data, &[MAX_LISTED], MAX_LIST_BYTES) {
        (Value::Null, _) => compact(&data),
        listed => listed,
    };
    Step {
        step: u8::try_from(number).unwrap_or(u8::MAX),
        tool: tool.spec.name.clone(),
        arguments: Value::Object(table.query.arguments.clone()),
        evidence: format!("{} {}", tool.source.service(), tool.spec.name),
        outcome: if table.rows.is_empty() {
            Outcome::NoMatch
        } else {
            Outcome::Found
        },
        data,
        data_truncated,
        sources: tools::linked(table),
    }
}

/// The deterministic findings in a sentence: errors first, as the owner sorted them.
fn plausibility_text(table: &Table, subject: &str, english: bool) -> String {
    const SHOWN: usize = 6;
    let text = |row: &Map<String, Value>, key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let reference = table
        .rows
        .iter()
        .map(|row| text(row, "reference"))
        .find(|reference| !reference.is_empty());
    if table.rows.is_empty() {
        return pick(
            english,
            format!("{subject} matches its reference."),
            format!("{subject} passt zu seiner Referenz."),
        );
    }
    let Some(reference) = reference else {
        return pick(
            english,
            format!(
                "There is no reference bill of materials to compare {subject} with. Mark a \
                 released revision of a similar product as reference."
            ),
            format!(
                "Für {subject} gibt es keine Referenz-Stückliste zum Vergleich. Markiere eine \
                 freigegebene Revision eines ähnlichen Produkts als Referenz."
            ),
        );
    };
    let mut items: Vec<String> = table
        .rows
        .iter()
        .take(SHOWN)
        .map(|row| {
            let name = text(row, "name");
            let change = text(row, "change");
            let change = if change.is_empty() {
                String::new()
            } else {
                format!(" ({change} %)")
            };
            let (en, de) = match text(row, "finding").as_str() {
                "missing_part" => ("missing", "fehlt"),
                "quantity_deviation" => ("check the quantity", "Menge prüfen"),
                "replaced_part" => ("replaced", "ersetzt"),
                "extra_part" => ("not in the reference", "nicht in der Referenz"),
                "cost_deviation" => ("material cost", "Materialkosten"),
                "no_price" => ("no purchase price", "kein Einkaufspreis"),
                "no_supplier" => ("no preferred supplier", "kein Hauptlieferant"),
                "prices_withheld" => ("prices not checked", "Preise nicht geprüft"),
                "no_price_no_supplier" => (
                    "neither purchase price nor preferred supplier",
                    "weder Einkaufspreis noch Hauptlieferant",
                ),
                _ => ("check", "prüfen"),
            };
            let what = pick(english, en.into(), de.into());
            if name.is_empty() {
                format!("{what}{change}")
            } else {
                format!("{what}: {name}{change}")
            }
        })
        .collect();
    let more = table.total.saturating_sub(SHOWN as u64);
    if more > 0 {
        items.push(pick(
            english,
            format!("{more} more"),
            format!("{more} weitere"),
        ));
    }
    pick(
        english,
        format!(
            "{subject} compared with the reference {reference}: {}.",
            items.join("; ")
        ),
        format!(
            "{subject} im Vergleich mit der Referenz {reference}: {}.",
            items.join("; ")
        ),
    )
}

fn pick(english: bool, en: String, de: String) -> String {
    if english { en } else { de }
}

fn label(row: &Map<String, Value>) -> String {
    let sku = row.get("sku").and_then(Value::as_str).unwrap_or("?");
    match row.get("name").and_then(Value::as_str) {
        Some(name) => format!("{sku} {name}"),
        None => sku.to_owned(),
    }
}

fn subject(sku: &str, revision: Option<&str>) -> String {
    match revision {
        Some(revision) => format!("{sku}/{revision}"),
        None => sku.to_owned(),
    }
}

/// The rows by label, an article with several revisions once.
fn articles(table: &Table) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    for item in table.rows.iter().map(label) {
        if !items.contains(&item) {
            items.push(item);
        }
    }
    items
}

/// The first articles, and how many more there are.
fn list(table: &Table, english: bool) -> String {
    const SHOWN: usize = 10;
    let mut items = articles(table);
    let more = items.len().saturating_sub(SHOWN);
    items.truncate(SHOWN);
    if more > 0 {
        items.push(pick(
            english,
            format!("{more} more"),
            format!("{more} weitere"),
        ));
    }
    if items.is_empty() {
        return pick(english, "nothing".into(), "nichts".into());
    }
    items.join(", ")
}

/// Open purchase lines as `SKU name: 4 EA from Supplier`, with the due date if asked.
fn arrivals(table: &Table, dated: bool, english: bool) -> String {
    const SHOWN: usize = 10;
    let mut items: Vec<String> = table
        .rows
        .iter()
        .take(SHOWN)
        .map(|row| {
            let supplier = row.get("supplier").and_then(Value::as_str).unwrap_or("?");
            let (from, on, confirmed) = if english {
                ("from", "on", "confirmed")
            } else {
                ("von", "am", "bestätigt")
            };
            let mut item = format!(
                "{}: {} {from} {supplier}",
                label(row),
                pieces(&row["open_quantity"], english)
            );
            if dated {
                let due = row.get("due_date").and_then(Value::as_str).unwrap_or("?");
                let due = pick(english, due.to_owned(), de_date(due));
                item.push_str(&format!(" {on} {due}"));
                if row.get("date_basis").and_then(Value::as_str) == Some("confirmed") {
                    item.push_str(&format!(" ({confirmed})"));
                }
            }
            item
        })
        .collect();
    let more = (table.total as usize).saturating_sub(SHOWN);
    if more > 0 {
        items.push(format!("+{more}"));
    }
    items.join("; ")
}

fn money(value: &Value, english: bool) -> String {
    let language = if english {
        Language::English
    } else {
        Language::German
    };
    let amount = amount::of_value(value, language);
    match (
        value["per"]["value"].as_str(),
        value["per"]["unit"].as_str(),
    ) {
        (Some("1"), Some(unit)) => format!("{amount}/{unit}"),
        (Some(per), Some(unit)) if english => format!("{amount} per {per} {unit}"),
        (Some(per), Some(unit)) => format!("{amount} pro {per} {unit}"),
        _ => amount,
    }
}

/// ` incl. VAT` when the row's sales price includes it.
fn sales_vat(row: &Map<String, Value>, english: bool) -> &'static str {
    let gross = row.get("sales_price_vat").and_then(Value::as_str) == Some("incl. VAT");
    let language = if english {
        Language::English
    } else {
        Language::German
    };
    amount::vat_note(gross, language)
}

fn quantity(value: &Value) -> String {
    format!(
        "{} {}",
        value["value"].as_str().unwrap_or("0"),
        value["unit"].as_str().unwrap_or("")
    )
}

/// A quantity as people say it: "12 Stück".
fn pieces(value: &Value, english: bool) -> String {
    match (value["value"].as_str(), value["unit"].as_str()) {
        (Some(count), Some("EA")) if english => format!("{count} pcs"),
        (Some(count), Some("EA")) => format!("{count} Stück"),
        _ => quantity(value),
    }
}

/// Master Data leaves the column out for someone who may not see purchase prices.
fn sees_purchase_prices(table: &Table) -> bool {
    table
        .columns
        .iter()
        .any(|column| column.key == "purchase_price")
}

fn prices(row: &Map<String, Value>, sees_purchase_prices: bool, english: bool) -> String {
    let article = label(row);
    let supplier = row.get("supplier").and_then(Value::as_str);
    let mut text = match (row.get("purchase_price"), supplier) {
        (Some(price), Some(supplier)) => pick(
            english,
            format!("{article} costs {} at {supplier}", money(price, true)),
            format!("{article} kostet bei {supplier} {}", money(price, false)),
        ),
        (Some(price), None) => pick(
            english,
            format!(
                "{article} costs {} at its preferred supplier",
                money(price, true)
            ),
            format!(
                "{article} kostet beim bevorzugten Lieferanten {}",
                money(price, false)
            ),
        ),
        (None, _) if !sees_purchase_prices => pick(
            english,
            format!("You may not see what {article} is bought for"),
            format!("Was {article} im Einkauf kostet, darfst du nicht sehen"),
        ),
        (None, _) => pick(
            english,
            format!("{article} has no purchase price"),
            format!("Für {article} ist kein Einkaufspreis hinterlegt"),
        ),
    };
    let number = row.get("supplier_article_number").and_then(Value::as_str);
    let lead_time = row.get("lead_time_days").and_then(Value::as_u64).map(days);
    match (number, lead_time) {
        (Some(number), Some((days, tage))) => text.push_str(&pick(
            english,
            format!(" (supplier article number {number}, lead time {days})"),
            format!(" (Lieferantenartikelnummer {number}, Lieferzeit {tage})"),
        )),
        (None, Some((days, tage))) => text.push_str(&pick(
            english,
            format!(" (lead time {days})"),
            format!(" (Lieferzeit {tage})"),
        )),
        _ => {}
    }
    if let Some(price) = row.get("sales_price") {
        let vat = sales_vat(row, english);
        text.push_str(&pick(
            english,
            format!("; it sells for {}{vat}.", money(price, true)),
            format!("; Verkaufspreis {}{vat}.", money(price, false)),
        ));
    } else {
        text.push('.');
    }
    for (key, english_label, german_label) in [
        ("purchase_price_breaks", "Purchase", "Einkauf"),
        ("sales_price_breaks", "Sales", "Verkauf"),
    ] {
        if let Some(breaks) = row.get(key).and_then(Value::as_str) {
            text.push_str(&pick(
                english,
                format!(" {english_label} quantity breaks: {breaks}."),
                format!(" Staffelpreise {german_label}: {breaks}."),
            ));
        }
    }
    text
}

/// The previous rows that have stock, with their stock added.
fn in_stock(previous: &Table, stock: Table) -> Table {
    let mut columns = previous.columns.clone();
    for key in ["on_hand", "available"] {
        if !columns.iter().any(|column| column.key == key) {
            let label = if key == "on_hand" {
                "On hand"
            } else {
                "Available"
            };
            columns.push(Column::new(key, label, ColumnType::Quantity));
        }
    }
    let rows: Vec<Map<String, Value>> = previous
        .rows
        .iter()
        .filter_map(|row| {
            let sku = row.get("sku")?.as_str()?;
            let found = stock
                .rows
                .iter()
                .find(|cells| cells.get("sku").and_then(Value::as_str) == Some(sku))?;
            let mut row = row.clone();
            for key in ["on_hand", "available"] {
                if let Some(value) = found.get(key) {
                    row.insert(key.to_owned(), value.clone());
                }
            }
            Some(row)
        })
        .collect();
    Table {
        kind: previous.kind.clone(),
        columns,
        total: rows.len() as u64,
        rows,
        sums: Vec::new(),
        note: None,
        query: stock.query,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(question: &str) -> Option<(Question, Language)> {
        recognize(question).map(|lookup| (lookup.question, lookup.language))
    }

    #[test]
    fn the_exact_questions_are_recognized() {
        use Language::{English, German};
        assert_eq!(
            asked("Welche Artikel enthalten NM2-AUT-00003?"),
            Some((Question::WhereUsed("NM2-AUT-00003".into()), German))
        );
        assert_eq!(
            asked("welcher ist der billigste?"),
            Some((Question::Cheapest, German))
        );
        assert_eq!(
            asked("nur die mit Bestand"),
            Some((Question::InStock, German))
        );
        assert_eq!(
            asked("Was kostet NM-MOTOR-48 bei welchem Lieferanten?"),
            Some((Question::Prices("NM-MOTOR-48".into()), German))
        );
        assert_eq!(
            asked("What does nm-motor-48 cost?"),
            Some((Question::Prices("NM-MOTOR-48".into()), English))
        );
        assert_eq!(
            asked("What is NM-1000 made of?"),
            Some((
                Question::Components {
                    sku: "NM-1000".into(),
                    revision: None
                },
                English
            ))
        );
        assert_eq!(asked("Stückliste anlegen"), None);
        assert_eq!(
            asked("Stückliste nm-1000/b"),
            Some((
                Question::Components {
                    sku: "NM-1000".into(),
                    revision: Some("B".into())
                },
                German
            ))
        );
        assert_eq!(
            asked("Which one is the cheapest"),
            Some((Question::Cheapest, English))
        );
        assert_eq!(
            asked("Ist die Stückliste NM-PACKER/b plausibel?"),
            Some((
                Question::Plausibility {
                    sku: "NM-PACKER".into(),
                    revision: Some("B".into())
                },
                German
            ))
        );
        assert_eq!(
            asked("Is the bill of materials NM-1000 plausible?"),
            Some((
                Question::Plausibility {
                    sku: "NM-1000".into(),
                    revision: None
                },
                English
            ))
        );
        // Anything that is not one SKU stays with the other paths.
        assert_eq!(asked("Was kostet der Motor bei welchem Lieferanten?"), None);
        assert_eq!(asked("Where is order 42 used?"), None);
        assert_eq!(asked("Wo stehen wir mit Auftrag 42?"), None);
    }

    #[test]
    fn examples_are_in_the_persons_language_and_about_their_question() {
        let offered: Vec<Offered> = ["open_invoices", "overdue_invoices", "bom_where_used"]
            .into_iter()
            .map(|name| Offered {
                source: typed::Source::Owner(crate::workspace::owner::Owner::Sales),
                spec: serde_json::from_value(json!({"name": name, "description": "Synthetic.",
                    "permission": "synthetic.read", "kind": "rows", "parameters": [],
                    "columns": []}))
                .unwrap(),
            })
            .collect();
        assert_eq!(
            examples(
                &offered,
                "Welche Rechnungen sind überfällig?",
                Language::German
            ),
            ["Welche Rechnungen sind offen?", "Überfällige Rechnungen"]
        );
        assert_eq!(
            examples(&offered, "unpaid invoices?", Language::English),
            ["Which invoices are open?", "Overdue invoices"]
        );
        assert_eq!(
            examples(&offered, "nur die mit Bestand", Language::German),
            ["Welche Artikel enthalten NM-1000?"]
        );
        assert!(examples(&offered, "Wie ist das Wetter?", Language::German).is_empty());
        assert!(
            examples(
                &offered,
                "Welche Lieferantenrechnungen sind offen?",
                Language::German
            )
            .is_empty()
        );
    }

    #[test]
    fn overdue_items_and_the_export_of_a_month_are_recognized() {
        use Language::{English, German};
        assert_eq!(
            asked("What is overdue?"),
            Some((Question::OverdueItems, English))
        );
        assert_eq!(
            asked("Was ist überfällig?"),
            Some((Question::OverdueItems, German))
        );
        let export = |month, year| Question::InvoiceExport { month, year };
        assert_eq!(
            asked("Prepare the export for November"),
            Some((export(11, None), English))
        );
        assert_eq!(
            asked("Bereite den Export für März 2025 vor."),
            Some((export(3, Some(2025)), German))
        );
        assert_eq!(asked("Prepare the export for Nov"), None);
        assert_eq!(asked("Prepare the export for November 25"), None);
        assert_eq!(
            asked("Bereite den Export für November und Dezember vor"),
            None
        );
    }

    #[test]
    fn asks_what_can_be_billed_in_plain_words() {
        for text in [
            "was darf ich heute abrechnen",
            "was kann ich heute abrechnen",
            "welche aufträge kann ich in rechnung stellen",
            "was ist geliefert, aber noch nicht berechnet",
            "was ist bei uns geliefert oder erledigt und noch nicht berechnet",
            "welche aufträge sind noch nicht abgerechnet",
            "für welche aufträge muss ich noch rechnungen schreiben",
        ] {
            assert_eq!(orders_to_bill(text), Some(Language::German), "{text}");
        }
        for text in [
            "what can i bill today",
            "which orders are delivered but not yet invoiced",
        ] {
            assert_eq!(orders_to_bill(text), Some(Language::English), "{text}");
        }
        for text in [
            "was kann ich bei auftrag 21 abrechnen",
            "welche aufträge sind schon berechnet",
            "was haben wir im november berechnet",
            "abrechnen",
        ] {
            assert_eq!(orders_to_bill(text), None, "{text}");
        }
    }

    #[test]
    fn arrivals_customers_users_and_ai_spend_are_recognized() {
        use Language::{English, German};
        assert_eq!(
            asked("What arrives tomorrow?"),
            Some((Question::ArrivingTomorrow, English))
        );
        assert_eq!(
            asked("Was kommt morgen?"),
            Some((Question::ArrivingTomorrow, German))
        );
        assert_eq!(
            asked("When do the motors arrive?"),
            Some((Question::Arrival("motors".into()), English))
        );
        assert_eq!(
            asked("Wann kommen die Motoren?"),
            Some((Question::Arrival("motoren".into()), German))
        );
        // A purchase order number asks about that order, even with more words after it.
        assert_eq!(
            asked("Wann kommt PO-00000030 laut Lieferantenbestätigung?"),
            None
        );
        assert_eq!(asked("Wann kommt Auftrag 28?"), None);
        assert_eq!(
            asked("Wann kommt NM-1000?"),
            Some((Question::Arrival("nm-1000".into()), German))
        );
        assert_eq!(
            asked("Who are our top customers?"),
            Some((Question::TopCustomers, English))
        );
        assert_eq!(
            asked("Top customers"),
            Some((Question::TopCustomers, English))
        );
        assert_eq!(asked("Top-Kunden"), Some((Question::TopCustomers, German)));
        for (text, period, language) in [
            ("Top Kunden nach Umsatz", json!({}), German),
            (
                "Welche Kunden haben letztes Jahr den höchsten Umsatz?",
                json!({"period": "last_year"}),
                German,
            ),
            ("Top customers by revenue", json!({}), English),
            (
                "Who are our best customers by revenue this month?",
                json!({"period": "this_month"}),
                English,
            ),
        ] {
            let ranked = Question::TopCustomersByRevenue(period);
            assert_eq!(asked(text), Some((ranked, language)), "{text}");
        }
        assert_eq!(
            asked("Welche Kunden haben nach Umsatz über 10 Bestellungen?"),
            None
        );
        assert_eq!(
            asked("Wie viele Benutzer haben wir?"),
            Some((Question::Users, German))
        );
        assert_eq!(
            asked("How much have we spent on AI?"),
            Some((Question::AiSpend, English))
        );
        assert_eq!(
            asked("gibt es offene angebote?"),
            Some((Question::OpenQuotations, German))
        );
        assert_eq!(
            asked("Was ist heute zu tun?"),
            Some((Question::AttentionToday, German))
        );
        assert_eq!(
            asked("welche aufträge sind überfällig?"),
            Some((Question::OverdueOrders, German))
        );
        assert_eq!(
            asked("Which orders are overdue?"),
            Some((Question::OverdueOrders, English))
        );
        assert_eq!(asked("überfällige bestellungen"), None);
        assert_eq!(
            asked("welche lieferantenrechnungen sind offen?"),
            Some((Question::SupplierInvoices { to_check: false }, German))
        );
        assert_eq!(
            asked("Which supplier invoices are unpaid?"),
            Some((Question::SupplierInvoices { to_check: false }, English))
        );
        assert_eq!(
            asked("Welche Lieferantenrechnungen sind zu prüfen?"),
            Some((Question::SupplierInvoices { to_check: true }, German))
        );
        assert_eq!(asked("welche rechnungen sind zu prüfen"), None);
        // A sentence is not the words of an article.
        assert_eq!(
            asked("When does the order for customer 42 of last week arrive?"),
            None
        );
    }

    #[test]
    fn only_previous_rows_with_stock_remain() {
        let columns = vec![Column::new("sku", "SKU", ColumnType::Text)];
        let row = |sku: &str| json!({"sku": sku}).as_object().cloned().unwrap_or_default();
        let previous = Table {
            kind: "article".into(),
            columns,
            rows: vec![row("A"), row("B")],
            total: 2,
            sums: Vec::new(),
            note: None,
            query: nabs_assistant_tools::Query {
                service: None,
                tool: "bom_where_used".into(),
                arguments: Map::new(),
            },
        };
        let mut stocked = row("B");
        stocked.insert("on_hand".into(), json!({"value": "3", "unit": "EA"}));
        let stock = Table {
            rows: vec![stocked],
            total: 1,
            query: nabs_assistant_tools::Query {
                service: Some("inventory".into()),
                tool: "article_stock".into(),
                arguments: Map::new(),
            },
            ..previous.clone()
        };
        let table = in_stock(&previous, stock);
        assert_eq!(table.rows.len(), 1);
        assert_eq!(
            table.rows[0]["on_hand"],
            json!({"value": "3", "unit": "EA"})
        );
        assert_eq!(table.columns.len(), 3);
        assert_eq!(table.query.tool, "article_stock");
    }

    #[test]
    fn a_withheld_purchase_price_is_not_called_missing() {
        let row = json!({"sku": "NM-1", "name": "Motor", "sales_price":
            {"amount": "48.50", "currency": "EUR", "per": {"value": "1", "unit": "EA"}}});
        let row = row.as_object().unwrap();
        let said = prices(row, false, false);
        assert!(
            said.contains("darfst du nicht sehen") && said.contains("Verkaufspreis"),
            "{said}"
        );
        assert!(prices(row, true, false).contains("kein Einkaufspreis hinterlegt"));
    }
}
