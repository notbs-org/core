//! The stock directory as a file.
use nabs_table_export::{Column, List, Paging, Show, column, key, label};

pub(crate) static LISTS: &[List] = &[List {
    path: "/v1/inventory/stock",
    name: label("Stock", "Bestand"),
    permission: "inventory.warehouse-stock.directory.read",
    paging: Paging::Query {
        after: "after",
        next: "next_after",
    },
    items: "rows",
    page: Some(50),
    search: &[],
    filters: &[],
    columns: STOCK,
}];

const STOCK: &[Column] = &[
    key("sku", "Article no.", "Artikelnummer", Show::Text("/sku")),
    key("sku", "Revision", "Revision", Show::Text("/revision")),
    key(
        "warehouse",
        "Warehouse",
        "Lager",
        Show::Text("/warehouse_code"),
    ),
    column(
        "warehouse",
        "Warehouse name",
        "Lagername",
        Show::Text("/warehouse_name"),
    ),
    key(
        "location",
        "Location",
        "Lagerplatz",
        Show::Text("/location_code"),
    ),
    column(
        "location",
        "Location name",
        "Lagerplatzname",
        Show::Text("/location_name"),
    ),
    column("physical", "In stock", "Bestand", Show::Number("/physical")),
    column(
        "reserved",
        "Reserved",
        "Reserviert",
        Show::Number("/reserved"),
    ),
    column("available", "Free", "Frei", Show::Number("/available")),
    column("physical", "Unit", "Einheit", Show::Text("/unit")),
];
