//! Commands through the real gateway, identity and owner client: the assistant prepares,
//! nothing is written before the person confirms, and the confirmation is the person's own
//! request to the owner, sent once.
use super::support::{Mock, Reply, exchange, serve};
use super::{BEARER, Gateway, ORGANIZATION, Setup, TENANT, scripted, tool};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use uuid::Uuid;

const CUSTOMER_ID: &str = "00000000-0000-4000-8000-0000000000b1";
const OTHER_CUSTOMER_ID: &str = "00000000-0000-4000-8000-0000000000b2";
const ARTICLE_ID: &str = "00000000-0000-4000-8000-0000000000a1";
const QUOTATION_ID: &str = "00000000-0000-4000-8000-0000000000e1";
const ORDER_ID: &str = "00000000-0000-4000-8000-0000000000c1";
const DRAFT_ID: &str = "00000000-0000-4000-8000-0000000000e9";
const LINE_ID: &str = "00000000-0000-4000-8000-0000000000c2";
const SUPPLIER_ID: &str = "00000000-0000-4000-8000-0000000000b9";
const PURCHASE_ORDER_ID: &str = "00000000-0000-4000-8000-0000000000d1";
const PURCHASE_LINE_ID: &str = "00000000-0000-4000-8000-0000000000d2";
const IMPORT_ID: &str = "00000000-0000-4000-8000-0000000000f1";
const APPLIED_IMPORT_ID: &str = "00000000-0000-4000-8000-0000000000f2";
const STOCK_IMPORT_ID: &str = "00000000-0000-4000-8000-0000000000f4";
const SHIPPED_ORDER_ID: &str = "00000000-0000-4000-8000-0000000000c5";
const SECOND_LINE_ID: &str = "00000000-0000-4000-8000-0000000000c6";
const WRITERS: [&str; 32] = [
    "master-data.classification.define",
    "master-data.classification.read",
    "sales.quotation.issue",
    "sales.quotation.record-decision",
    "procurement.purchase-order.issue",
    "procurement.purchase-order.confirmation.write",
    "manufacturing.bom-revision.draft",
    "master-data.company-profile.read",
    "master-data.article.register",
    "master-data.purchase-price.read",
    "sales.invoice.read",
    "sales.quotation.draft.write",
    "sales.quotation.read",
    "sales.quotation.convert",
    "sales.order.draft.create",
    "sales.order.confirm",
    "sales.order.read",
    "master-data.partner.read",
    "master-data.article.read",
    "manufacturing.plan.read",
    "procurement.purchase-order.draft.write",
    "procurement.purchase-order.read",
    "inventory.reservation.read",
    "inventory.purchase-receipt.write",
    "inventory.shipment.write",
    "inventory.stock-threshold.read",
    "master-data.import.check",
    "master-data.import.apply",
    "inventory.stock-correction.write",
    "sales.order.cancel",
    "sales.order.change",
    "documents.mail.send",
];
const WRITES: [&str; 13] = [
    "/v1/sales/quotations",
    "/v1/sales/quotations/00000000-0000-4000-8000-0000000000e1/conversion",
    "/v1/procurement/sales-orders/00000000-0000-4000-8000-0000000000c1/purchase-orders",
    "/v1/inventory/purchase-orders/00000000-0000-4000-8000-0000000000d1/receipts",
    "/v1/inventory/sales-orders/00000000-0000-4000-8000-0000000000c1/shipments",
    "/v1/imports/00000000-0000-4000-8000-0000000000f1/apply",
    "/v1/inventory/stock-corrections",
    "/v1/inventory/stock-imports/00000000-0000-4000-8000-0000000000f4/apply",
    "/v1/sales/orders/00000000-0000-4000-8000-0000000000c5/remainder-cancellation",
    "/v1/sales/orders/00000000-0000-4000-8000-0000000000c1/change",
    "/v1/procurement/reorder-purchase-orders",
    "/v1/procurement/order-purchase-orders",
    "/v1/documents/mail/outbound",
];

fn each(value: u32) -> Value {
    json!({"value": value.to_string(), "unit": "EA"})
}

fn eur(amount: &str) -> Value {
    json!({"amount": amount, "currency": "EUR"})
}

fn read(seen: &super::support::Seen) -> (u16, Value) {
    let body: Value = serde_json::from_str(&seen.body).unwrap_or(Value::Null);
    match seen.path.as_str() {
        "/v1/partners:search" if body["role"] == "supplier" => (
            200,
            json!({"matches": [{"id": SUPPLIER_ID, "code": "SUP-WORKS",
                "name": "Synthetic Supply", "roles": ["supplier"]}], "truncated": false}),
        ),
        "/v1/procurement/reorder-proposal" => (
            200,
            json!({"complete": true, "articles": [
                {"sku": "NM-2000", "product_revision": "B", "name": "Spare",
                 "minimum_stock": each(20), "available": each(6), "on_order": each(1), "drafted": each(1),
                 "waiting": each(3), "reorder": each(15)},
                {"sku": "NM-3000", "product_revision": null, "name": "Seal kit",
                 "minimum_stock": each(10), "available": each(0), "on_order": each(0), "drafted": each(0),
                 "waiting": each(0), "reorder": each(10)}],
                "purchase_orders": [{"supplier": {"id": SUPPLIER_ID, "code": "SUP-WORKS",
                                                   "name": "Synthetic Supply"},
                    "currency": "EUR", "expected_date": "2026-12-25", "total": eur("75.00"),
                    "lines": [{"sku": "NM-2000", "product_revision": "B", "name": "Spare",
                               "quantity": each(15),
                               "unit_price": {"amount": "5", "currency": "EUR", "per": each(1)},
                               "net": eur("75.00"), "lead_time_days": 10}]}],
                "unresolved": [{"sku": "NM-3000", "product_revision": null, "name": "Seal kit",
                                "missing": each(10), "reason": "no_preferred_supplier"}]}),
        ),
        "/v1/partners:search" => {
            let mut matches = vec![json!({"id": CUSTOMER_ID, "code": "CUST-SYN",
                "name": "Synthetic Works", "roles": ["customer"]})];
            if body["query"] == "works" {
                matches.push(json!({"id": OTHER_CUSTOMER_ID, "code": "CUST-OTH",
                    "name": "Other Works", "roles": ["customer"]}));
            }
            (200, json!({"matches": matches, "truncated": false}))
        }
        "/v1/articles:search" if seen.body.contains("PS-2026") => {
            (200, json!({"matches": [], "truncated": false}))
        }
        "/v1/articles:find-by-sku?sku=PS-2026-0002"
        | "/v1/articles:find-by-sku?sku=PS-2026-0099" => (404, Value::Null),
        "/v1/inventory/instances?serial_number=PS-2026-0002" => (
            200,
            json!({"items": [{"instance_id": ORDER_ID, "serial_number": "PS-2026-0002",
                "sku": "NM-1000", "shipment_id": ORDER_ID, "sales_order_id": ORDER_ID,
                "shipped_at": "2026-12-20T09:00:00Z"}], "total": 1}),
        ),
        "/v1/inventory/instances?serial_number=PS-2026-0099" => {
            (200, json!({"items": [], "total": 0}))
        }
        "/v1/sales/invoices/by-number/INV-00000099" => (404, Value::Null),
        "/v1/sales/invoices/00000000-0000-4000-8000-000000000101/payments" => (
            200,
            json!({"item": {"customer": "Synthetic Works", "issued_at": "2026-12-06T09:00:00Z",
                "due_date": "2026-12-20", "total": eur("595.00"), "remaining": eur("95.00"),
                "status": "overdue"}, "payments": []}),
        ),
        "/v1/articles:search" => (
            200,
            json!({"matches": [{"article_id": ARTICLE_ID, "sku": "NM-1000", "name": "Machine NM"}],
                   "truncated": false}),
        ),
        "/v1/partners/00000000-0000-4000-8000-0000000000b9" => (
            200,
            json!({"id": SUPPLIER_ID, "code": "SUP-WORKS", "name": "Synthetic Supply",
                   "profile": {"contact": "Max Lieferant, orders@supply.example", "language": "en"}}),
        ),
        "/v1/partners/00000000-0000-4000-8000-0000000000b1" => (
            200,
            json!({"id": CUSTOMER_ID, "code": "CUST-SYN", "name": "Synthetic Works",
                   "profile": {"contact": "Erika Muster <einkauf@works.example>", "language": "de"}}),
        ),
        "/v1/articles/00000000-0000-4000-8000-0000000000a1" => (
            200,
            json!({"article_id": ARTICLE_ID, "sku": "NM-1000", "name": "Machine NM", "revision": 1}),
        ),
        "/v1/articles:find-by-sku?sku=NM-2000" => (
            200,
            json!({"article_id": ORDER_ID, "sku": "NM-2000", "name": "Spare", "revision": 1}),
        ),
        "/v1/manufacturing/where-used/NM-1000?mode=direct&limit=100" => (
            200,
            json!({"items": [
                {"relation": "direct", "parent": {"sku": "LINE-2", "revision": "1.0"}},
                {"relation": "direct", "parent": {"sku": "LINE-1", "revision": "1.1"}},
                {"relation": "direct", "parent": {"sku": "LINE-1", "revision": "1.0"}}]}),
        ),
        "/v1/articles:find-by-sku?sku=NM-3000" => (
            200,
            json!({"article_id": SHIPPED_ORDER_ID, "sku": "NM-3000", "name": "Seal kit",
                   "revision": 1}),
        ),
        "/v1/articles:find-by-sku?sku=NM-1000" => (
            200,
            json!({"article_id": ARTICLE_ID, "sku": "NM-1000", "name": "Machine NM",
                   "revision": 1, "commercial": {"kind": "goods", "sales_price": {
                       "amount": "1200", "currency": "EUR", "per": each(1)}}}),
        ),
        "/v1/sales/invoices/by-number/INV-00000012" => (
            200,
            json!({
                "id":"00000000-0000-4000-8000-000000000101","invoice_number":"INV-00000012",
                "customer":{"id":CUSTOMER_ID}
            }),
        ),
        "/v1/sales/invoices/by-number/INV-00000013" => (
            200,
            json!({
                "id":"00000000-0000-4000-8000-000000000102","invoice_number":"INV-00000013",
                "customer":{"id":CUSTOMER_ID}
            }),
        ),
        "/v1/sales/invoices/by-number/INV-00000014" => (
            200,
            json!({
                "id":"00000000-0000-4000-8000-000000000103","invoice_number":"INV-00000014",
                "customer":{"id":CUSTOMER_ID}
            }),
        ),
        "/v1/sales/invoices/00000000-0000-4000-8000-000000000102/payments" => {
            (200, json!({"item": {"status": "open"}, "payments": []}))
        }
        "/v1/sales/invoices/00000000-0000-4000-8000-000000000103/payments" => (
            200,
            json!({"item": {"status": "cancelled"}, "payments": []}),
        ),
        "/v1/sales/quotations?quotation_number=SQ-00000012&limit=1" => (
            200,
            json!({"items": [{"id": QUOTATION_ID, "revision": 4, "status": "accepted",
                "quotation_number": "SQ-00000012", "offer": {
                    "customer": {"id": CUSTOMER_ID, "revision": 1, "code": "CUST-SYN",
                                 "name": "Synthetic Works", "profile": {}},
                    "lines": [{"id": LINE_ID, "sku": "NM-1000", "product_revision": "A",
                               "name": "Machine NM", "quantity": each(2),
                               "unit_price": {"amount": "1200.00", "currency": "EUR",
                                              "per": each(1)},
                               "net": eur("2400.00")}],
                    "currency": "EUR", "subtotal": eur("2400.00"), "total": eur("2400.00")}}],
                "next_after": null}),
        ),
        "/v1/sales/order-directory/combined?order_number=SO-00000042" => (
            200,
            json!({"items": [{"kind": "legacy", "order_number": "SO-00000042", "order": {
                "id": ORDER_ID, "status": "confirmed", "revision": 2, "lines": [],
                "customer": {"id": CUSTOMER_ID}}}], "next_after": null}),
        ),
        "/v1/sales/order-directory/combined?order_number=SO-00000044" => (
            200,
            json!({"items": [{"kind": "legacy", "order_number": "SO-00000044", "order": {
                "id": ORDER_ID, "status": "cancelled", "revision": 2, "lines": [],
                "customer": {"id": CUSTOMER_ID}}}], "next_after": null}),
        ),
        "/v1/sales/order-directory/combined?order_number=SO-00000043" => (
            200,
            json!({"items": [{"kind": "legacy", "order_number": "SO-00000043", "order": {
                "id": SHIPPED_ORDER_ID, "status": "confirmed", "revision": 3,
                "lines": [
                    {"id": LINE_ID, "sku": "NM-1000", "product_revision": "A",
                     "name": "Machine NM", "quantity": each(10)},
                    {"id": SECOND_LINE_ID, "sku": "NM-2000", "name": "Spare",
                     "quantity": each(2)}],
                "fulfillment": {"status": "partly_shipped", "shipments": [], "lines": [
                    {"line_id": LINE_ID, "ordered": each(10), "shipped": each(6), "open": each(4)},
                    {"line_id": SECOND_LINE_ID, "ordered": each(2), "shipped": each(2),
                     "open": each(0)}]}}}], "next_after": null}),
        ),
        "/v1/procurement/sales-orders/00000000-0000-4000-8000-0000000000c1/purchase-proposal" => (
            200,
            json!({"sales_order_id": ORDER_ID, "sales_revision": 2, "purchase_orders": [{
                "supplier": {"id": SUPPLIER_ID, "code": "SUP-WORKS", "name": "Synthetic Supply"},
                "currency": "EUR", "expected_date": "2026-12-29", "total": eur("40.00"),
                "lines": [{"sku": "NM-2000", "product_revision": "B", "name": "Spare",
                           "quantity": each(4), "unit_price": {"amount": "10.00",
                           "currency": "EUR", "per": each(1)}, "net": eur("40.00"),
                           "lead_time_days": 14}]}],
                "unresolved": [{"sku": "NM-3000", "product_revision": null, "name": null,
                                "missing": each(1), "reason": "no_preferred_supplier"}]}),
        ),
        "/v1/procurement/order-purchase-orders?purchase_order_number=PO-00000007&limit=1" => (
            200,
            json!({"items": [{"purchase_order_id": PURCHASE_ORDER_ID,
                "purchase_order_number": "PO-00000007", "sales_order_id": ORDER_ID,
                "state": "issued", "supplier": {"id": SUPPLIER_ID, "code": "SUP-WORKS",
                "name": "Synthetic Supply"}}], "next_cursor": null}),
        ),
        "/v1/sales/quotations/00000000-0000-4000-8000-0000000000e9/accept" => (
            200,
            json!({"id": DRAFT_ID, "quotation_number": "SQ-00000014", "status": "accepted", "revision": 3}),
        ),
        "/v1/sales/quotations/00000000-0000-4000-8000-0000000000e9" => (
            200,
            json!({"id": DRAFT_ID, "revision": 1, "status": "draft", "version": 1, "offer": {
                "customer": {"id": CUSTOMER_ID, "code": "CUST-SYN", "name": "Synthetic Works"},
                "lines": [{"sku": "NM-1000", "name": "Machine NM", "quantity": each(2),
                           "net": eur("2400.00")}],
                "total": eur("2400.00")}}),
        ),
        "/v1/sales/quotations?quotation_number=SQ-00000014&limit=1" => (
            200,
            json!({"items": [{"id": DRAFT_ID, "revision": 2, "status": "issued", "version": 1,
                "quotation_number": "SQ-00000014", "offer": {
                "customer": {"id": CUSTOMER_ID, "code": "CUST-SYN", "name": "Synthetic Works"},
                "lines": [{"sku": "NM-1000", "name": "Machine NM", "quantity": each(2),
                           "net": eur("2400.00")}],
                "total": eur("2400.00")}}]}),
        ),
        "/v1/procurement/order-purchase-orders/00000000-0000-4000-8000-0000000000e9" => (
            200,
            json!({"purchase_order_id": DRAFT_ID, "purchase_order_number": null, "revision": 1,
                "state": "draft", "supplier": {"id": SUPPLIER_ID, "code": "SUP-WORKS",
                "name": "Synthetic Supply"}, "lines": [{"line_id": PURCHASE_LINE_ID,
                "sku": "NM-2000", "name": "Spare", "quantity": each(10), "net": eur("50.00")}],
                "total": eur("50.00")}),
        ),
        "/v1/procurement/order-purchase-orders?purchase_order_number=PO-00000008&limit=1" => (
            200,
            json!({"items": [{"purchase_order_id": DRAFT_ID,
                "purchase_order_number": "PO-00000008", "revision": 2, "state": "issued",
                "expected_date": "2026-12-29", "confirmation": null,
                "supplier": {"id": SUPPLIER_ID, "code": "SUP-WORKS", "name": "Synthetic Supply"},
                "lines": [{"line_id": PURCHASE_LINE_ID, "sku": "NM-2000", "name": "Spare",
                "supplier_article_number": null, "received": each(0), "quantity": each(10),
                "unit_price": {"amount": "5", "currency": "EUR", "per": each(1)}}]}]}),
        ),
        "/v1/manufacturing/bom-articles?skus=NM-1000,NM-2000,NM-3000" => (
            200,
            json!({"items": [{"sku": "NM-3000", "revisions": [
                {"revision": "v1.1", "status": "released", "effective": true}]}]}),
        ),
        "/v1/manufacturing/bom-articles?skus=NM-1000" => (
            200,
            json!({"items": [{"sku": "NM-1000", "revisions": [
                {"revision": "v1.0", "status": "released", "effective": true}]}]}),
        ),
        "/v1/manufacturing/boms/NM-1000/v1.0" => (
            200,
            json!({"sku": "NM-1000", "revision": "v1.0", "lines": [
                {"position": 1, "sku": "NM-2000", "name": "Synthetic part", "pieces": 4,
                 "unit": "EA", "quantity": each(4)},
                {"position": 2, "sku": "NM-3000", "name": "Synthetic drive", "pieces": 1,
                 "unit": "EA", "quantity": each(1)}]}),
        ),
        "/v1/manufacturing/bom-articles?skus=NM-2000,NM-3000" => (
            200,
            json!({"items": [{"sku": "NM-2000", "revisions": [
                {"revision": "draft", "status": "draft", "effective": false}]}]}),
        ),
        "/v1/inventory/purchase-orders/00000000-0000-4000-8000-0000000000d1/receipts" => (
            200,
            json!({"purchase_order_id": PURCHASE_ORDER_ID, "purchase_order_number": "PO-00000007",
                "sales_order_id": ORDER_ID, "state": "open", "expected_date": "2026-12-29",
                "lines": [{"line_id": PURCHASE_LINE_ID, "sku": "NM-2000", "product_revision": "B",
                           "ordered": each(4), "received": each(1), "open": each(3)}],
                "receipts": []}),
        ),
        "/v1/inventory/sales-orders/00000000-0000-4000-8000-0000000000c1/shipments" => (
            200,
            json!({"sales_order_id": ORDER_ID, "lines": [{"line_id": LINE_ID, "sku": "NM-1000",
                "product_revision": "A", "ordered": each(3), "shipped": each(0),
                "ready": each(2), "outstanding": each(1)}], "shipments": []}),
        ),
        "/v1/inventory/sales-orders/00000000-0000-4000-8000-0000000000c5/shipments" => (
            200,
            json!({"sales_order_id": SHIPPED_ORDER_ID, "lines": [{"line_id": LINE_ID,
                "sku": "NM-1000", "product_revision": "A", "ordered": each(10),
                "shipped": each(10), "ready": each(0), "outstanding": each(0)}],
                "shipments": []}),
        ),
        "/v1/imports/00000000-0000-4000-8000-0000000000f1?only=errors" => (
            200,
            json!({"id": IMPORT_ID, "kind": "partners", "status": "checked",
                "ignored_columns": [], "result": null, "check": {
                    "counts": {"new": 12, "changed": 3, "unchanged": 40, "error": 2,
                               "created": 0, "updated": 0},
                    "rows": [
                        {"row": 4, "key": "K-BAD", "status": "error",
                         "errors": ["roles: customer, supplier or both"]},
                        {"row": 9, "key": "", "status": "error",
                         "errors": ["code: 1-32 letters, digits or hyphens", "name: 1-120 characters"]}]}}),
        ),
        "/v1/imports/00000000-0000-4000-8000-0000000000f2?only=errors" => (
            200,
            json!({"id": APPLIED_IMPORT_ID, "kind": "articles", "status": "applied",
                "ignored_columns": [], "check": {"counts": {}, "rows": []},
                "result": {"counts": {"new": 0, "changed": 0, "unchanged": 1, "error": 0,
                                      "created": 5, "updated": 2}, "rows": []}}),
        ),
        "/v1/inventory/article-stock/revisions?sku=NM-1000" => (
            200,
            json!({"sku": "NM-1000", "unit": "EA", "revisions": [{"product_revision": "A",
                "available": each(0), "on_hand": each(5)}]}),
        ),
        "/v1/inventory/stock-corrections/preview?sku=NM-1000&product_revision=A&counted=3" => (
            200,
            json!({"sku": "NM-1000", "product_revision": "A", "warehouse_id": PURCHASE_LINE_ID,
                "expected": each(5), "counted": each(3),
                "difference": {"value": "-2", "unit": "EA"}, "available": each(0),
                "allocations": [], "withdrawals": [
                    {"sales_order_id": ORDER_ID, "line_id": LINE_ID,
                     "delivery_date": "2026-12-30", "quantity": each(2)}]}),
        ),
        "/v1/sales/order-directory/combined?order_id=00000000-0000-4000-8000-0000000000c1&limit=1" => {
            (
                200,
                json!({"items": [{"kind": "legacy", "order_number": "SO-00000042", "order": {
                "id": ORDER_ID, "status": "confirmed",
                "customer": {"id": CUSTOMER_ID, "name": "Synthetic Works"}, "lines": []}}],
                "next_after": null}),
            )
        }
        "/v1/inventory/stock-imports/00000000-0000-4000-8000-0000000000f4?only=errors" => (
            200,
            json!({"id": STOCK_IMPORT_ID, "kind": "stock", "status": "checked", "result": null,
                "check": {"counts": {"new": 4, "changed": 1, "unchanged": 7, "error": 1},
                    "withdrawals": [{"sales_order_id": ORDER_ID, "quantity": each(1)}],
                    "rows": [{"row": 3, "key": "NM-9999", "status": "error",
                              "errors": ["sku: no stock pool for this revision"]}]}}),
        ),
        "/v1/procurement/sales-orders/00000000-0000-4000-8000-0000000000c1/delivery-date-proposal" => {
            (
                200,
                json!({"sales_order_id": ORDER_ID, "sales_revision": 2, "blocked": false,
                "today": "2026-12-15", "delivery_date": "2027-01-05", "lines": [
                    {"line_id": LINE_ID, "sku": "NM-1000", "product_revision": "A",
                     "name": "Machine NM", "quantity": each(2), "delivery_date": "2027-01-05",
                     "unknown": null, "sources": [
                        {"source": "reserved", "quantity": each(1), "date": "2026-12-15"},
                        {"source": "new_purchase", "quantity": each(1), "date": "2027-01-05",
                         "supplier": {"id": SUPPLIER_ID, "code": "SUP-WORKS",
                                      "name": "Synthetic Supply"},
                         "lead_time_days": 21}]}]}),
            )
        }
        "/v1/procurement/delivery-date-proposal" if body["lines"][0]["sku"] == "NM-1000" => (
            200,
            json!({"today": "2026-12-15", "delivery_date": "2026-12-28", "lines": [
                {"sku": "NM-1000", "product_revision": null, "name": "Machine NM",
                 "quantity": body["lines"][0]["quantity"], "delivery_date": "2026-12-28",
                 "unknown": null, "sources": [
                    {"source": "stock", "quantity": each(1), "date": "2026-12-15"},
                    {"source": "purchase_order", "quantity": each(1), "date": "2026-12-28",
                     "date_basis": "confirmed", "purchase_order_id": PURCHASE_ORDER_ID,
                     "purchase_order_number": "PO-00000007"}]}]}),
        ),
        "/v1/procurement/delivery-date-proposal" => (
            200,
            json!({"today": "2026-12-15", "delivery_date": null, "lines": [
                {"sku": body["lines"][0]["sku"], "product_revision": null, "name": "Spare",
                 "quantity": body["lines"][0]["quantity"], "delivery_date": null,
                 "unknown": "no_lead_time", "sources": []}]}),
        ),
        _ => (404, json!({})),
    }
}

/// Owner fixture: reads answer from facts; writes record a command, or are refused.
async fn owners(refuse: Arc<AtomicBool>) -> Mock {
    serve(move |seen| {
        if seen.method == "POST" && WRITES.contains(&seen.path.as_str()) {
            if refuse.load(Ordering::SeqCst) {
                return Reply::json(
                    403,
                    &json!({"type": "about:blank", "title": "Forbidden", "status": 403,
                            "detail": "Missing grant"}),
                );
            }
            let body: Value = serde_json::from_str(&seen.body).unwrap();
            return Reply::json(201, &json!({"recorded": body}));
        }
        if seen.path == "/v1/manufacturing/boms:import?dry_run=true" {
            return Reply::json(200, &json!({"revisions": [
                {"sku": "NM-2000", "revision": "draft", "identifier": "NM-2000/draft", "outcome": "created"},
                {"sku": "NM-1000", "revision": "draft", "identifier": "NM-1000/draft", "outcome": "created"}]}));
        }
        if seen.path == "/v1/classification/classes:check" {
            // Every class is new; "Dauer" is an attribute the company has, in hours.
            let mut said: Value = serde_json::from_str(&seen.body).unwrap();
            for class in said["classes"].as_array_mut().unwrap() {
                class["status"] = json!("new");
                for attribute in class["attributes"].as_array_mut().unwrap() {
                    attribute["status"] = json!("new");
                    if attribute["name"] == "Dauer" {
                        let hours = json!({"type": "decimal", "unit": "H"});
                        let fits = attribute["constraint"] == hours;
                        attribute["status"] = json!(if fits { "known" } else { "differs" });
                        attribute["constraint"] = hours;
                    }
                }
            }
            return Reply::json(200, &said);
        }
        if seen.path == "/v1/imports" {
            if seen.body.contains("Motor") {
                return Reply::json(
                    201,
                    &json!({"id": IMPORT_ID, "kind": "articles", "status": "checked",
                        "ignored_columns": [], "result": null, "check": {
                            "counts": {"new": 1, "changed": 1, "unchanged": 0, "error": 0,
                                       "created": 0, "updated": 0},
                            "rows": [
                                {"row": 2, "key": "NEU-1", "status": "new",
                                 "tags": [{"name": "Neu", "new": true}],
                                 "attributes": [{"name": "Nennleistung", "after": "2 KW"}]},
                                {"row": 3, "key": "NM-1000", "status": "changed",
                                 "changes": ["attributes"], "class": "Motor",
                                 "attributes": [{"name": "Nennleistung", "before": "1.5 KW",
                                                 "after": "2 KW"}]}]}}),
                );
            }
            if seen.body.contains("Antriebseinheit") {
                return Reply::json(
                    201,
                    &json!({"id": IMPORT_ID, "kind": "articles", "status": "checked",
                        "ignored_columns": [], "result": null, "check": {
                            "counts": {"new": 0, "changed": 1, "unchanged": 0, "error": 0,
                                       "created": 0, "updated": 0},
                            "rows": [{"row": 2, "key": "NM-1000", "status": "changed",
                                      "changes": ["name"]}]}}),
                );
            }
            if seen.body.contains("SUP-WORKS\",\"9") {
                let price = |amount: &str| {
                    json!({"amount": amount, "currency": "EUR",
                                                  "per": {"value": "1", "unit": "EA"}})
                };
                return Reply::json(
                    201,
                    &json!({"id": IMPORT_ID, "kind": "articles", "status": "checked",
                        "ignored_columns": [], "result": null, "check": {
                            "counts": {"new": 0, "changed": 1, "unchanged": 0, "error": 0,
                                       "created": 0, "updated": 0},
                            "rows": [{"row": 2, "key": "NM-1000", "status": "changed",
                                "changes": ["purchase_price", "preferred_supplier", "tags"],
                                "tags": [{"name": "Dreh", "new": false}],
                                "purchase": {
                                    "price": {"before": price("7.5"), "after": price("8.2")},
                                    "supplier": {"after": {"code": "SUP-WORKS",
                                                           "name": "Synthetic Supply"}},
                                    "lead_time_days": {"before": 5, "after": 9}}}]}}),
                );
            }
            let bad = seen.body.contains("Doppelt");
            return Reply::json(
                201,
                &json!({"id": IMPORT_ID, "kind": "articles", "status": "checked",
                    "ignored_columns": [], "result": null, "check": {
                        "counts": {"new": 2, "changed": 0, "unchanged": 0, "error": u8::from(bad),
                                   "created": 0, "updated": 0},
                        "rows": if bad { json!([{"row": 3, "key": "NEU-1", "status": "error",
                                                 "errors": ["Repeats NEU-1 of row 2"]}]) }
                                else { json!([]) }}}),
            );
        }
        let (status, body) = read(seen);
        Reply::json(status, &body)
    })
    .await
}

fn config(owner: &Mock, model: Option<Value>) -> Value {
    let mut config = json!({
        "master_data": owner.addr, "inventory": owner.addr, "procurement": owner.addr,
        "sales": owner.addr, "manufacturing": owner.addr, "documents": owner.addr
    });
    if let Some(model) = model {
        config["model"] = model;
    }
    config
}

fn writes(owner: &Mock) -> Vec<super::support::Seen> {
    owner
        .requests()
        .into_iter()
        .filter(|seen| seen.method == "POST" && WRITES.contains(&seen.path.as_str()))
        .collect()
}

async fn call(gateway: &Gateway, method: &str, path: &str, tenant: Uuid) -> (u16, Value) {
    let (tenant, organization) = (tenant.to_string(), ORGANIZATION.to_string());
    exchange(
        gateway.addr,
        method,
        path,
        &[
            ("authorization", BEARER),
            ("x-nabs-tenant", &tenant),
            ("x-nabs-organization", &organization),
        ],
        None,
    )
    .await
}

#[tokio::test]
async fn each_command_is_prepared_from_owner_facts_and_nothing_is_written() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let cases = [
        (
            "Create a quotation for 2 machines for customer Synthetic Works",
            "sales_quotation",
            WRITES[0],
            "Create a draft quotation for Synthetic Works (CUST-SYN): 2 pcs NM-1000 Machine NM \
             at EUR 1,200.00 = EUR 2,400.00. Total EUR 2,400.00 at today's catalog prices; Sales \
             prices the draft when it saves it.",
        ),
        (
            "Convert quotation SQ-00000012 into an order",
            "sales_order_from_quotation",
            WRITES[1],
            "Create the confirmed Sales order from quotation SQ-00000012 for Synthetic Works \
             (CUST-SYN): 2 pcs NM-1000 A Machine NM = EUR 2,400.00. Total EUR 2,400.00.",
        ),
        (
            "Order the missing parts for order 42",
            "purchase_order_drafts",
            WRITES[2],
            "Create 1 draft purchase order for the missing parts of order SO-00000042: from \
             Synthetic Supply (SUP-WORKS): 4 pcs NM-2000 B = EUR 40.00, total EUR 40.00, \
             expected 2026-12-29. Not proposed: NM-3000 1 pcs (no supplier is set, the person has to name one). \
             Procurement computes the proposal again when you confirm; no supplier is contacted.",
        ),
        (
            "Receive purchase order PO-00000007",
            "goods_receipt",
            WRITES[3],
            "Book the goods receipt of everything still open on purchase order PO-00000007 from \
             Synthetic Supply (SUP-WORKS): 3 pcs NM-2000 B. Inventory adds it to stock and fills \
             waiting reservations.",
        ),
        (
            "Liefere Auftrag 42 aus",
            "shipment",
            WRITES[4],
            "Aus Auftrag SO-00000042 liefern: 2 Stück NM-1000 A. Wartet noch auf Ware: 1 Stück \
             NM-1000 A. Das Lager vergibt die nächste Lieferscheinnummer.",
        ),
    ];
    for (text, command, path, summary) in cases {
        let (status, body) = gateway.ask(text).await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["kind"], "assistant_answer", "{body}");
        assert_eq!(body["source"], "deterministic");
        assert_eq!(body["answer"], summary, "{text}");
        let proposal = &body["proposal"];
        assert_eq!(proposal["command"], command, "{body}");
        assert_eq!(proposal["status"], "pending");
        assert_eq!(proposal["summary"], summary);
        assert_eq!(proposal["request"]["method"], "POST");
        assert_eq!(proposal["request"]["path"], path);
        assert!(!body["sources"].as_array().unwrap().is_empty(), "{body}");
        assert!(!body.to_string().contains(&TENANT.to_string()));
    }
    // Everything has shipped: said plainly, and nothing is prepared.
    let (_, body) = gateway.ask("Ship order 43").await;
    assert_eq!(
        body["answer"],
        "Order SO-00000043 has nothing left to ship."
    );
    assert!(body["proposal"].is_null(), "{body}");
    // Preparing only reads: no owner command was sent.
    assert!(writes(&owner).is_empty());
    for seen in owner.requests() {
        assert_eq!(seen.headers["authorization"], BEARER);
    }
}

#[tokio::test]
async fn confirming_sends_the_exact_request_once_with_the_persons_own_credentials() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let (_, body) = gateway.ask("Ship order 42").await;
    let proposal = body["proposal"].clone();
    let id = proposal["id"].as_str().unwrap();
    let confirmation = format!("/v1/workspace/proposals/{id}/confirmation");
    assert_eq!(proposal["confirm"], confirmation);
    assert_eq!(
        proposal["request"]["body"]["lines"],
        json!([{"line_id": LINE_ID, "quantity": each(2)}])
    );
    // Another scope does not see the proposal and cannot confirm it.
    let other = Uuid::from_u128(77);
    assert_eq!(call(&gateway, "POST", &confirmation, other).await.0, 404);
    assert!(writes(&owner).is_empty());

    let (status, result) = call(&gateway, "POST", &confirmation, TENANT).await;
    assert_eq!(status, 201, "{result}");
    assert_eq!(result["replayed"], false);
    assert_eq!(result["proposal"]["status"], "confirmed");
    assert_eq!(result["result"]["service"], "inventory");
    assert_eq!(
        result["result"]["body"]["recorded"],
        proposal["request"]["body"]
    );
    let sent = writes(&owner);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].headers["authorization"], BEARER);
    assert_eq!(sent[0].headers["x-nabs-tenant"], TENANT.to_string());
    assert_eq!(
        sent[0].headers["x-nabs-organization"],
        ORGANIZATION.to_string()
    );
    let body: Value = serde_json::from_str(&sent[0].body).unwrap();
    assert_eq!(body, proposal["request"]["body"]);

    // Single use: a repeat returns the recorded answer without a second command.
    let (status, again) = call(&gateway, "POST", &confirmation, TENANT).await;
    assert_eq!(status, 200, "{again}");
    assert_eq!(again["replayed"], true);
    assert_eq!(again["result"], result["result"]);
    assert_eq!(writes(&owner).len(), 1);
    let path = format!("/v1/workspace/proposals/{id}");
    assert_eq!(
        call(&gateway, "GET", &path, TENANT).await.1["status"],
        "confirmed"
    );
    assert_eq!(call(&gateway, "DELETE", &path, TENANT).await.0, 409);

    // A cancelled proposal cannot be confirmed.
    let (_, body) = gateway.ask("Ship order 42").await;
    let id = body["proposal"]["id"].as_str().unwrap();
    let path = format!("/v1/workspace/proposals/{id}");
    assert_eq!(call(&gateway, "DELETE", &path, TENANT).await.0, 204);
    let (status, problem) = call(&gateway, "POST", &format!("{path}/confirmation"), TENANT).await;
    assert_eq!(status, 409);
    assert_eq!(problem["title"], "Proposal cancelled");
    assert_eq!(writes(&owner).len(), 1);
    assert_eq!(
        call(&gateway, "GET", "/v1/workspace/proposals/not-an-id", TENANT)
            .await
            .0,
        404
    );
}

#[tokio::test]
async fn the_owners_refusal_is_passed_through() {
    let refuse = Arc::new(AtomicBool::new(true));
    let owner = owners(refuse.clone()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let (_, body) = gateway.ask("Receive purchase order 7").await;
    let id = body["proposal"]["id"].as_str().unwrap();
    let confirmation = format!("/v1/workspace/proposals/{id}/confirmation");
    let (status, problem) = call(&gateway, "POST", &confirmation, TENANT).await;
    assert_eq!(status, 403);
    assert_eq!(
        problem,
        json!({"type": "about:blank", "title": "Forbidden", "status": 403, "detail": "Missing grant"})
    );
    // The owner's answer is final for this proposal.
    refuse.store(false, Ordering::SeqCst);
    assert_eq!(call(&gateway, "POST", &confirmation, TENANT).await.0, 403);
    assert_eq!(writes(&owner).len(), 1);
    let path = format!("/v1/workspace/proposals/{id}");
    assert_eq!(
        call(&gateway, "GET", &path, TENANT).await.1["status"],
        "rejected"
    );
}

#[tokio::test]
async fn a_missing_permission_is_named_and_names_never_guess() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(
        &["sales.order.read", "master-data.article.read"],
        config(&owner, None),
        None,
    )
    .await;
    let (status, body) = gateway.ask("Ship order 42").await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["answer"],
        "You may not ship orders; you are missing inventory.shipment.write, inventory.reservation.read."
    );
    assert_eq!(
        body["missing_permissions"],
        json!(["inventory.shipment.write", "inventory.reservation.read"])
    );
    assert!(body.get("proposal").is_none());
    assert_eq!(owner.count(), 0);

    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let (_, body) = gateway
        .ask("Create a quotation for 2 machines for customer works")
        .await;
    assert!(body.get("proposal").is_none(), "{body}");
    assert_eq!(
        body["answer"],
        "Several customers match \"works\": CUST-SYN (Synthetic Works), CUST-OTH (Other Works). \
         Ask again with the exact one."
    );
    assert_eq!(body["candidates"][1]["id"], OTHER_CUSTOMER_ID);
}

#[tokio::test]
async fn the_model_proposes_what_was_asked_in_free_words() {
    let owner = owners(Arc::default()).await;
    let model = scripted(vec![
        tool(
            "partner_search",
            &json!({"role": "customer", "query": "Synthetic Works"}),
        ),
        tool("article_search", &json!({"query": "machine"})),
        tool(
            "propose_quotation",
            &json!({"customer": "Synthetic Works", "lines": [{"article": "NM-1000", "quantity": 2}]}),
        ),
    ])
    .await;
    let setup = Setup::new();
    let gateway = Gateway::start_with_config(
        &WRITERS,
        config(&owner, Some(setup.model(model.addr))),
        None,
    )
    .await;
    let (status, body) = gateway
        .ask("Synthetic Works wants two of our machines, please prepare an offer")
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "model");
    assert_eq!(body["proposal"]["command"], "sales_quotation", "{body}");
    assert_eq!(
        body["proposal"]["request"]["body"]["offer"]["lines"],
        json!([{"sku": "NM-1000", "quantity": each(2)}])
    );
    let request: Value = serde_json::from_str(&model.requests()[0].body).unwrap();
    assert!(request["tools"].to_string().contains("propose_shipment"));
    assert!(writes(&owner).is_empty());
}

#[tokio::test]
async fn what_waits_for_the_person_is_not_prepared_a_second_time() {
    let owner = owners(Arc::default()).await;
    let accept = || {
        tool(
            "propose_quotation_decision",
            &json!({"quotation": "SQ-14", "decision": "accepted"}),
        )
    };
    let waits = "Das Angebot SQ-00000014 wartet noch auf dich, oder?";
    let model = scripted(vec![accept(), accept(), super::done(waits)]).await;
    let setup = Setup::new();
    let gateway = Gateway::start_with_config(
        &WRITERS,
        config(&owner, Some(setup.model(model.addr))),
        None,
    )
    .await;
    let session = Uuid::from_u128(5).to_string();
    let say = |text: &str| json!({"text": text, "mode": "assistant_v1", "allow_model": true, "session_id": session});
    let (_, body) = gateway.send(TENANT, &say("SQ-14 ist angenommen")).await;
    assert!(body["proposal"]["id"].is_string(), "{body}");
    let (_, body) = gateway.send(TENANT, &say("Und danach?")).await;
    assert_eq!(body["answer"], waits, "{body}");
    assert!(body["proposal"].is_null(), "{body}");
}

/// What one command prepares, as the model or a person's own program names it.
async fn prepared(command: &str, arguments: &Value) -> Value {
    let owner = owners(Arc::default()).await;
    let model = scripted(vec![tool(command, arguments), super::done("Was noch?")]).await;
    let mut setup = Setup::new();
    // All proposal tools at once, with room for a second step.
    setup.max_input_tokens = 12_000;
    let gateway = Gateway::start_with_config(
        &WRITERS,
        config(&owner, Some(setup.model(model.addr))),
        None,
    )
    .await;
    // Numbers a call names must come from the person.
    let (status, body) = gateway
        .ask("PO-00000007, PO-00000008, SQ-00000014: mach den nächsten Schritt")
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(writes(&owner).is_empty());
    body
}

#[tokio::test]
async fn a_quotation_and_a_purchase_order_go_on_from_their_drafts() {
    let id = json!(DRAFT_ID);
    let body = prepared(
        "propose_quotation_issue",
        &json!({"quotation": id, "valid_until": "2099-01-31"}),
    )
    .await;
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "quotation_issue", "{body}");
    assert_eq!(proposal["permission"], "sales.quotation.issue");
    assert_eq!(
        proposal["request"]["body"],
        json!({"expected_revision": 1, "valid_until": "2099-01-31"})
    );
    let body = prepared(
        "propose_quotation_issue",
        &json!({"quotation": id, "valid_until": "2020-01-31"}),
    )
    .await;
    assert!(body["proposal"].is_null(), "{body}");
    let body = prepared(
        "propose_quotation_decision",
        &json!({"quotation": "SQ-14", "decision": "accepted"}),
    )
    .await;
    assert_eq!(
        body["proposal"]["request"]["path"],
        format!("/v1/sales/quotations/{DRAFT_ID}/accept"),
        "{body}"
    );
    let body = prepared(
        "propose_purchase_order_issue",
        &json!({"purchase_order": id}),
    )
    .await;
    assert_eq!(
        body["proposal"]["request"]["path"],
        format!("/v1/procurement/order-purchase-orders/{DRAFT_ID}/issue"),
        "{body}"
    );
    let body = prepared(
        "propose_supplier_date",
        &json!({"purchase_order": "PO-8", "delivery_date": "2027-01-15", "reference": "AB-77"}),
    )
    .await;
    let request = &body["proposal"]["request"]["body"];
    assert_eq!(request["delivery_date"], "2027-01-15", "{body}");
    assert_eq!(request["supplier_reference"], "AB-77");
    assert_eq!(
        request["lines"],
        json!([{"line_id": PURCHASE_LINE_ID, "delivery_date": "2027-01-15"}])
    );
    assert!(request.get("amendments").is_none() && request.get("mail_id").is_none());
}

#[tokio::test]
async fn the_assistant_goes_on_after_the_person_confirmed() {
    let owner = owners(Arc::default()).await;
    let accept = json!({"quotation": "SQ-14", "decision": "accepted",
                        "then": "Danach den Auftrag anlegen"});
    let model = scripted(vec![
        tool("propose_quotation_decision", &accept),
        super::done("Der Auftrag kommt als Nächstes, oder?"),
    ])
    .await;
    let setup = Setup::new();
    let gateway = Gateway::start_with_config(
        &WRITERS,
        config(&owner, Some(setup.model(model.addr))),
        None,
    )
    .await;
    let session = Uuid::from_u128(5).to_string();
    let say = |text: &str| json!({"text": text, "mode": "assistant_v1", "allow_model": true, "session_id": session});
    let (_, body) = gateway
        .send(TENANT, &say("SQ-14 ist angenommen, leg den Auftrag an"))
        .await;
    assert_eq!(body["next"], "Danach den Auftrag anlegen", "{body}");
    let id = body["proposal"]["id"].as_str().unwrap();
    let confirmation = format!("/v1/workspace/proposals/{id}/confirmation");
    let (status, body) = call(&gateway, "POST", &confirmation, TENANT).await;
    assert!((200..300).contains(&status), "{status} {body}");
    gateway
        .send(TENANT, &say("Weiter: Danach den Auftrag anlegen"))
        .await;
    // The model reads what it prepared and that the person confirmed it.
    let asked = &model.requests()[1].body;
    for known in [
        "propose_quotation_decision",
        "What became of the change you prepared",
        "confirmed",
    ] {
        assert!(asked.contains(known), "{known}: {asked}");
    }
}

#[tokio::test]
async fn a_part_of_a_delivery_is_booked_and_never_more_than_expected() {
    let receipt = |pieces: u32| {
        json!({"purchase_order_number": "PO-7",
               "lines": [{"article": "NM-2000", "quantity": pieces}]})
    };
    let body = prepared("propose_goods_receipt", &receipt(2)).await;
    assert_eq!(
        body["proposal"]["request"]["body"]["lines"],
        json!([{"line_id": PURCHASE_LINE_ID, "quantity": each(2)}]),
        "{body}"
    );
    // Three are open.
    let body = prepared("propose_goods_receipt", &receipt(4)).await;
    assert!(body["proposal"].is_null(), "{body}");
}

#[tokio::test]
async fn a_parts_list_is_compared_without_changing_anything() {
    let body = prepared(
        "compare_parts_list",
        &json!({"assembly": "NM-1000", "lines": [
            {"article": "NM-2000", "quantity": 6}, {"article": "ZZ-9", "quantity": 2}]}),
    )
    .await;
    assert!(body["proposal"].is_null(), "{body}");
    let step = body["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["tool"] == "compare_parts_list")
        .unwrap_or_else(|| panic!("{body}"));
    let result = &step["data"];
    assert_eq!(result["found"][0]["sku"], "NM-2000", "{step}");
    // Nothing has that number, but something is alike: the person decides.
    assert_eq!(result["unclear"][0]["article"], "ZZ-9", "{result}");
    let bom = &result["bill_of_materials"];
    assert_eq!(bom["version"], "v1.0");
    assert_eq!(bom["other_quantity"][0]["in_bill_of_materials"], 4);
    assert_eq!(bom["only_in_the_bill_of_materials"][0]["sku"], "NM-3000");
}

#[tokio::test]
async fn several_articles_are_one_proposal() {
    let articles = |second: &str| {
        json!({"articles": [
            {"sku": "neu-1", "name": "Halter 1/2\"", "purchase_price": "7.50",
             "supplier": "SUP-WORKS", "lead_time_days": 14},
            {"sku": second, "name": "Doppelt oder neu", "sales_price": "12.00", "kind": "goods"},
            {"sku": "NM-1000", "name": "Gibt es"}]})
    };
    let body = prepared("propose_articles", &articles("NEU-1")).await;
    assert!(body["proposal"].is_null(), "{body}");

    let mut good = articles("NEU-2");
    good["articles"][1]["name"] = json!("Winkel");
    let body = prepared("propose_articles", &good).await;
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "master_data_import", "{body}");
    assert_eq!(proposal["request"]["path"], WRITES[5]);
    let shown = &proposal["details"]["articles"];
    assert_eq!(shown.as_array().unwrap().len(), 2, "{shown}");
    assert_eq!(shown[0]["sku"], "NEU-1");
    assert_eq!(shown[0]["kind"], "bought_in_part");
    assert_eq!(shown[0]["purchase_price"]["amount"], "7.5");
    assert!(
        shown[0]["supplier"]
            .as_str()
            .unwrap()
            .starts_with("SUP-WORKS")
    );
    let summary = proposal["summary"].as_str().unwrap();
    assert!(
        summary.contains("NM-1000") && summary.contains("2 "),
        "{summary}"
    );
}

#[tokio::test]
async fn an_article_and_a_bill_of_materials_are_prepared_with_everything_known() {
    let body = prepared(
        "propose_article",
        &json!({"sku": "PS-2026-0099", "name": "Halter", "kind": "bought_in_part",
                "purchase_price": "7.50", "sales_price": "12.00",
                "supplier": "SUP-WORKS", "lead_time_days": 14}),
    )
    .await;
    assert_eq!(
        body["proposal"]["details"]["commercial"],
        json!({"kind": "bought_in_part",
               "purchase_price": {"amount": "7.5", "currency": "EUR",
                                  "per": {"value": "1", "unit": "EA"}},
               "sales_price": {"amount": "12", "currency": "EUR",
                               "per": {"value": "1", "unit": "EA"}},
               "preferred_supplier": {"partner_id": SUPPLIER_ID, "lead_time_days": 14}}),
        "{body}"
    );
    let lines =
        json!([{"article": "NM-2000", "quantity": 8}, {"article": "NM-3000", "quantity": 1}]);
    let body = prepared(
        "propose_bill_of_materials",
        &json!({"article": "NM-1000", "lines": lines}),
    )
    .await;
    assert_eq!(
        body["proposal"]["request"]["body"],
        json!({"sku": "NM-1000", "lines": [
            {"sku": "NM-2000", "pieces": 8}, {"sku": "NM-3000", "pieces": 1, "revision": "v1.1"}]}),
        "{body}"
    );
    // A measured part is asked for in its unit.
    let lines = json!([{"article": "NM-2000", "quantity": 2.35, "unit": "m"},
                       {"article": "NM-3000", "quantity": 1}]);
    let body = prepared(
        "propose_bill_of_materials",
        &json!({"article": "NM-1000", "lines": lines}),
    )
    .await;
    let cable = json!({"value": "2.35", "unit": "M"});
    let proposal = &body["proposal"];
    assert_eq!(
        proposal["request"]["body"]["lines"][0],
        json!({"sku": "NM-2000", "quantity": cable}),
        "{body}"
    );
    assert_eq!(proposal["details"]["lines"][0]["quantity"], cable);
    let summary = proposal["summary"].as_str().unwrap();
    assert!(summary.contains("2.35 M NM-2000"), "{summary}");
    // An assembly in it gets its own draft with the same confirmation; one with its own list
    // keeps the version that applies.
    let body = prepared(
        "propose_bill_of_materials",
        &json!({"article": "NM-1000", "lines": [{"article": "NM-2000", "quantity": 2}],
                "assemblies": [{"article": "NM-2000", "lines": [
                    {"article": "NM-3000", "quantity": 3}]}]}),
    )
    .await;
    let proposal = &body["proposal"];
    assert_eq!(
        proposal["request"]["path"], "/v1/manufacturing/boms:import",
        "{body}"
    );
    let node = &proposal["request"]["body"]["components"][0];
    assert_eq!(node["quantity"], "2", "{body}");
    assert_eq!(node["components"][0]["revision"], "v1.1", "{body}");
    let below = &proposal["details"]["assemblies"][0];
    assert_eq!(below["exists"], false);
    assert_eq!(below["lines"][0]["revision"], "v1.1", "{body}");
    let summary = proposal["summary"].as_str().unwrap();
    assert!(summary.contains("NM-2000, NM-1000"), "{summary}");
    // One draft per article: the same again finds it.
    let body = prepared(
        "propose_bill_of_materials",
        &json!({"article": "NM-2000", "lines": [{"article": "NM-3000", "quantity": 1}]}),
    )
    .await;
    assert!(body["proposal"].is_null(), "{body}");
}

#[tokio::test]
async fn article_classes_are_prepared_with_the_attributes_they_need() {
    let classes = |duration: Value| {
        json!({"classes": [
            {"name": "Inbetriebnahme", "attributes": [
                duration,
                {"name": "Einsatzort", "type": "choice", "choices": ["Werk", "Kunde"], "required": true}]},
            {"name": "Wartung", "attributes": [{"name": "Nachweis", "type": "yes_no"}]}]})
    };
    let hours = json!({"name": "Dauer", "type": "number", "unit": "H"});
    let body = prepared("propose_article_classes", &classes(hours)).await;
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "article_classes", "{body}");
    assert_eq!(proposal["permission"], "master-data.classification.define");
    let request = &proposal["request"];
    assert_eq!(request["path"], "/v1/classification/classes");
    let first = &request["body"]["classes"][0];
    assert_eq!(first["attributes"][0]["constraint"]["unit"], "H");
    assert_eq!(first["attributes"][1]["required"], true);
    assert_eq!(proposal["details"]["classes"][1]["name"], "Wartung");
    let summary = proposal["summary"].as_str().unwrap();
    for part in [
        "Dauer (H)",
        "Einsatzort (Werk / Kunde, Pflicht)",
        "Neue Attribute: Einsatzort, Nachweis",
    ] {
        assert!(summary.contains(part), "{summary}");
    }
    // The name is taken by another kind of value: nothing is prepared.
    let words = json!({"name": "Dauer", "type": "text"});
    let body = prepared("propose_article_classes", &classes(words)).await;
    assert!(body["proposal"].is_null(), "{body}");
}

#[tokio::test]
async fn an_uploaded_file_is_imported_only_after_confirmation() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let goal = |text: &str, id: &str| json!({"text": text, "mode": "assistant_v1", "allow_model": false, "import_id": id});
    let (status, body) = gateway
        .send(TENANT, &goal("Import this file", IMPORT_ID))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "deterministic");
    let summary = "Import customers and suppliers from the file: 12 new, 3 changed, 40 \
        unchanged. 2 rows have errors and are skipped: row 4 (K-BAD: roles: customer, supplier \
        or both), row 9 (code: 1-32 letters, digits or hyphens; name: 1-120 characters). Master \
        Data checks every row again when you confirm.";
    assert_eq!(body["answer"], summary);
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "master_data_import");
    assert_eq!(proposal["permission"], "master-data.import.apply");
    assert_eq!(proposal["request"]["service"], "master-data");
    assert_eq!(proposal["request"]["path"], WRITES[5]);
    assert_eq!(proposal["details"]["counts"]["new"], 12);
    assert!(writes(&owner).is_empty());

    let confirmation = proposal["confirm"].as_str().unwrap();
    let (status, result) = call(&gateway, "POST", confirmation, TENANT).await;
    assert_eq!(status, 201, "{result}");
    assert_eq!(call(&gateway, "POST", confirmation, TENANT).await.0, 200);
    assert_eq!(writes(&owner).len(), 1);

    // German words get a German answer; an imported file is not proposed again.
    let (_, body) = gateway
        .send(
            TENANT,
            &goal("Bitte die Datei importieren", APPLIED_IMPORT_ID),
        )
        .await;
    assert_eq!(
        body["answer"],
        "Diese Datei ist bereits importiert: 5 angelegt, 2 geändert, 1 unverändert, 0 mit Fehlern."
    );
    assert!(body.get("proposal").is_none(), "{body}");
    let (_, body) = gateway
        .send(
            TENANT,
            &goal("Import this file", "00000000-0000-4000-8000-0000000000f3"),
        )
        .await;
    assert!(body.get("proposal").is_none(), "{body}");

    // Only in assistant mode, with a canonical id and without other selections.
    for invalid in [
        json!({"text": "Import this file", "import_id": IMPORT_ID}),
        goal("Import this file", "not-an-id"),
        json!({"text": "Import this file", "mode": "assistant_v1", "import_id": IMPORT_ID,
               "warehouse_id": IMPORT_ID}),
    ] {
        assert_eq!(gateway.send(TENANT, &invalid).await.0, 400, "{invalid}");
    }

    // Without the import permission the missing grant is named.
    let gateway = Gateway::start_with_config(
        &["master-data.import.check", "master-data.partner.read"],
        config(&owner, None),
        None,
    )
    .await;
    let (_, body) = gateway
        .send(TENANT, &goal("Import this file", IMPORT_ID))
        .await;
    assert_eq!(
        body["answer"],
        "You may not import master data; you are missing master-data.import.apply."
    );
    assert!(body.get("proposal").is_none());
    assert_eq!(writes(&owner).len(), 1);
}

#[tokio::test]
async fn a_counted_stock_is_booked_as_one_correction_after_confirmation() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let goal = |text: &str| json!({"text": text, "mode": "assistant_v1", "allow_model": false});
    let (status, body) = gateway
        .send(TENANT, &goal("We only have 3 of Machine NM left"))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "deterministic");
    assert_eq!(
        body["answer"],
        "Correct the stock of NM-1000 A Machine NM: Inventory expects 5 pcs, counted 3 pcs, \
        difference -2 pcs. Reason: \"We only have 3 of Machine NM left\". Free stock does not \
        cover the missing pieces, so these orders give reserved pieces back and wait for them \
        again: SO-00000042 (Synthetic Works) 2 pcs. Inventory books it as one correction if the \
        stock is still 5 pcs when you confirm."
    );
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "stock_correction");
    assert_eq!(proposal["permission"], "inventory.stock-correction.write");
    assert_eq!(proposal["request"]["service"], "inventory");
    assert_eq!(proposal["request"]["path"], WRITES[6]);
    let request = &proposal["request"]["body"];
    assert_eq!(request["sku"], "NM-1000");
    assert_eq!(request["product_revision"], "A");
    assert_eq!(request["counted"], each(3));
    assert_eq!(request["expected"], each(5));
    assert!(writes(&owner).is_empty());

    let confirmation = proposal["confirm"].as_str().unwrap();
    assert_eq!(call(&gateway, "POST", confirmation, TENANT).await.0, 201);
    assert_eq!(call(&gateway, "POST", confirmation, TENANT).await.0, 200);
    assert_eq!(writes(&owner).len(), 1);

    // The same count is understood in German; without the write permission it is named.
    let gateway = Gateway::start_with_config(
        &["inventory.reservation.read", "master-data.article.read"],
        config(&owner, None),
        None,
    )
    .await;
    for text in [
        "Wir haben nur noch 3 von Machine NM",
        "Bestand von NM-1000 auf 3 setzen",
    ] {
        let (_, body) = gateway.send(TENANT, &goal(text)).await;
        assert!(body.get("proposal").is_none(), "{body}");
        assert!(
            body["answer"]
                .as_str()
                .unwrap()
                .contains("inventory.stock-correction.write"),
            "{body}"
        );
    }
    assert_eq!(writes(&owner).len(), 1);
}

#[tokio::test]
async fn an_uploaded_stock_file_is_booked_only_after_confirmation() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let goal = json!({"text": "Book this stock file", "mode": "assistant_v1",
                      "allow_model": false, "stock_import_id": STOCK_IMPORT_ID});
    let (status, body) = gateway.send(TENANT, &goal).await;
    assert_eq!(status, 200, "{body}");
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "stock_import", "{body}");
    assert_eq!(proposal["request"]["path"], WRITES[7]);
    let answer = body["answer"].as_str().unwrap();
    assert!(answer.starts_with("Book stock from the file: 4 articles get their opening stock, 1 are corrected, 7 unchanged."), "{answer}");
    assert!(
        answer.contains("SO-00000042 (Synthetic Works) 1 pcs"),
        "{answer}"
    );
    assert!(writes(&owner).is_empty());
    let confirmation = proposal["confirm"].as_str().unwrap();
    assert_eq!(call(&gateway, "POST", confirmation, TENANT).await.0, 201);
    assert_eq!(writes(&owner).len(), 1);

    // One selected file at a time.
    let mut both = goal.clone();
    both["import_id"] = json!(IMPORT_ID);
    assert_eq!(gateway.send(TENANT, &both).await.0, 400);
}

#[tokio::test]
async fn the_open_rest_of_an_order_is_cancelled_only_after_confirmation() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let goal = |text: &str| json!({"text": text, "mode": "assistant_v1", "allow_model": false});
    let (status, body) = gateway
        .send(
            TENANT,
            &goal("The customer no longer wants the rest of order 43"),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "deterministic");
    assert_eq!(
        body["answer"],
        "Cancel the open rest of order SO-00000043: 4 pcs NM-1000 A Machine NM. Every line keeps \
        what has shipped; lines with nothing shipped leave the order. Reason: \"The customer no \
        longer wants the rest of order 43\". Sales applies it only if the order is still at \
        revision 3 when you confirm; Inventory then hands the released reserved pieces to the \
        next waiting orders."
    );
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "order_remainder_cancellation");
    assert_eq!(proposal["permission"], "sales.order.cancel");
    assert_eq!(proposal["request"]["service"], "sales");
    assert_eq!(proposal["request"]["path"], WRITES[8]);
    let request = &proposal["request"]["body"];
    assert_eq!(request["expected_revision"], 3);
    assert_eq!(
        request["reason"],
        "The customer no longer wants the rest of order 43"
    );
    assert!(request.get("lines").is_none(), "{request}");
    assert!(writes(&owner).is_empty());

    let confirmation = proposal["confirm"].as_str().unwrap();
    assert_eq!(call(&gateway, "POST", confirmation, TENANT).await.0, 201);
    assert_eq!(call(&gateway, "POST", confirmation, TENANT).await.0, 200);
    assert_eq!(writes(&owner).len(), 1);

    // Nothing shipped yet: the whole order is cancelled the normal way, not proposed here.
    let (_, body) = gateway
        .send(TENANT, &goal("Storniere den Rest von Auftrag 42"))
        .await;
    assert!(body.get("proposal").is_none(), "{body}");
    assert!(
        body["answer"]
            .as_str()
            .unwrap()
            .contains("den ganzen Auftrag stornieren"),
        "{body}"
    );

    // Without the cancel permission it is named, and nothing is prepared.
    let readers: Vec<&str> = WRITERS
        .into_iter()
        .filter(|permission| *permission != "sales.order.cancel")
        .collect();
    let gateway = Gateway::start_with_config(&readers, config(&owner, None), None).await;
    let (_, body) = gateway
        .send(TENANT, &goal("Cancel the rest of order 43"))
        .await;
    assert!(body.get("proposal").is_none(), "{body}");
    assert!(
        body["answer"]
            .as_str()
            .unwrap()
            .contains("sales.order.cancel"),
        "{body}"
    );
    assert_eq!(writes(&owner).len(), 1);
}

#[tokio::test]
async fn a_proposed_delivery_date_is_set_on_the_order_only_after_confirmation() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let goal = |text: &str| json!({"text": text, "mode": "assistant_v1", "allow_model": false});
    let (status, body) = gateway
        .send(TENANT, &goal("When can we deliver order 42?"))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "deterministic");
    assert_eq!(
        body["answer"],
        "2 pcs NM-1000 A Machine NM: 2027-01-05 (1 pcs reserved, 1 pcs to buy from Synthetic \
         Supply, not ordered yet (21 days lead time, there on 2027-01-05 if ordered today)). Earliest delivery date if we order today: 2027-01-05. Asking \
         reserved and ordered nothing. Set the delivery date of order SO-00000042 to \
         2027-01-05 (now: none). Sales applies it only if the order is still at revision 2 \
         when you confirm."
    );
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "order_delivery_date");
    assert_eq!(proposal["permission"], "sales.order.change");
    assert_eq!(proposal["request"]["service"], "sales");
    assert_eq!(proposal["request"]["path"], WRITES[9]);
    let request = &proposal["request"]["body"];
    assert_eq!(request["expected_revision"], 2);
    assert_eq!(request["delivery_date"], "2027-01-05");
    assert!(request.get("lines").is_none(), "{request}");
    assert!(writes(&owner).is_empty());
    let confirmation = proposal["confirm"].as_str().unwrap();
    assert_eq!(call(&gateway, "POST", confirmation, TENANT).await.0, 201);
    assert_eq!(call(&gateway, "POST", confirmation, TENANT).await.0, 200);
    assert_eq!(writes(&owner).len(), 1);

    // A question about pieces of an article is answered without a model and proposes nothing.
    let (status, body) = gateway
        .send(TENANT, &goal("Wann können wir 2x NM-1000 liefern?"))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "deterministic");
    assert!(body.get("proposal").is_none(), "{body}");
    assert_eq!(
        body["answer"],
        "2 Stück NM-1000 Machine NM: 28.12.2026 (1 Stück aus dem Lager, 1 Stück aus PO-00000007 \
         (bestätigt 28.12.2026)). Frühester Liefertermin: 28.12.2026. Die Frage hat nichts \
         reserviert oder bestellt."
    );
    let asked = owner
        .requests()
        .into_iter()
        .find(|seen| seen.path == "/v1/procurement/delivery-date-proposal")
        .unwrap();
    let asked: Value = serde_json::from_str(&asked.body).unwrap();
    assert_eq!(
        asked,
        json!({"lines": [{"sku": "NM-1000", "quantity": {"value": "2", "unit": "EA"}}]})
    );
    // Without a lead time the date is unknown, never guessed.
    let (_, body) = gateway
        .send(TENANT, &goal("When can we deliver 3 pieces of NM-2000"))
        .await;
    assert!(
        body["answer"]
            .as_str()
            .unwrap()
            .contains("no date, the article has no preferred supplier with a lead time"),
        "{body}"
    );
    assert_eq!(writes(&owner).len(), 1);

    // Who may read but not change orders gets the date and the missing permission.
    let readers: Vec<&str> = WRITERS
        .into_iter()
        .filter(|permission| *permission != "sales.order.change")
        .collect();
    let gateway = Gateway::start_with_config(&readers, config(&owner, None), None).await;
    let (_, body) = gateway
        .send(TENANT, &goal("Wann können wir Auftrag 42 liefern"))
        .await;
    assert!(body.get("proposal").is_none(), "{body}");
    let answer = body["answer"].as_str().unwrap();
    assert!(
        answer.contains("Frühester Liefertermin, wenn wir heute bestellen: 05.01.2027"),
        "{body}"
    );
    assert!(answer.contains("sales.order.change"), "{body}");
    assert_eq!(writes(&owner).len(), 1);
}

#[tokio::test]
async fn stock_is_reordered_and_bought_only_after_confirmation() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let goal = |text: &str| json!({"text": text, "mode": "assistant_v1", "allow_model": false});
    // The question answers and proposes nothing.
    let (status, body) = gateway
        .send(TENANT, &goal("What do I need to reorder?"))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["source"], "deterministic");
    assert_eq!(
        body["answer"],
        "Below minimum stock: NM-2000 (Spare): minimum 20, 6 free, 1 on order, 1 in drafts, 3 needed by \
         waiting orders, reorder 15; NM-3000 (Seal kit): minimum 10, 0 free, 0 on order, 0 in \
         drafts, 0 needed by waiting orders, reorder 10. Proposed purchase order from Synthetic Supply \
         (SUP-WORKS): 15 pcs NM-2000 Spare, total EUR 75.00, expected 2026-12-25. Not proposed, buy by \
         hand or complete the article: NM-3000 (no supplier is set, the person has to name one). Say \"Order what needs \
         reordering\" to draft these purchase orders. Asking ordered nothing."
    );
    assert!(body["proposal"].is_null(), "{body}");

    let (status, body) = gateway
        .send(TENANT, &goal("Order what needs reordering"))
        .await;
    assert_eq!(status, 200, "{body}");
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "reorder_purchase_orders");
    assert_eq!(
        proposal["permission"],
        "procurement.purchase-order.draft.write"
    );
    assert_eq!(proposal["request"]["path"], WRITES[10]);
    assert!(proposal["request"]["body"]["command_id"].is_string());
    assert!(writes(&owner).is_empty());
    let confirmation = proposal["confirm"].as_str().unwrap();
    assert_eq!(call(&gateway, "POST", confirmation, TENANT).await.0, 201);
    assert_eq!(writes(&owner).len(), 1);

    // A stated purchase order for stock names the supplier and the articles.
    let (status, body) = gateway
        .send(TENANT, &goal("Order 3 of machines from Synthetic Supply"))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["answer"],
        "Create a draft purchase order for stock from Synthetic Supply (SUP-WORKS): 3 pcs NM-1000 \
         Machine NM. Each article's purchase price is filled in with the draft; nothing is sent to the supplier until the order is issued."
    );
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "stock_purchase_order");
    assert_eq!(proposal["request"]["path"], WRITES[11]);
    let request = &proposal["request"]["body"];
    assert_eq!(request["supplier_id"], SUPPLIER_ID);
    assert_eq!(
        request["lines"],
        json!([{"sku": "NM-1000", "quantity": each(3)}])
    );
    assert_eq!(writes(&owner).len(), 1);
    let confirmation = proposal["confirm"].as_str().unwrap();
    assert_eq!(call(&gateway, "POST", confirmation, TENANT).await.0, 201);
    assert_eq!(writes(&owner).len(), 2);
}

#[tokio::test]
async fn a_purchase_order_is_mailed_to_the_supplier_only_after_confirmation() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let (status, body) = gateway
        .ask("Send purchase order PO-00000007 to the supplier")
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["answer"],
        "Send purchase order PO-00000007 to Synthetic Supply (SUP-WORKS) at orders@supply.example: \
         subject \"Purchase order PO-00000007\", with the purchase order PDF attached. The mail \
         goes out from the company mailbox and is stored with the purchase order."
    );
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "purchase_order_mail", "{body}");
    assert_eq!(proposal["request"]["path"], "/v1/documents/mail/outbound");
    let request = &proposal["request"]["body"];
    assert_eq!(request["to"], json!(["orders@supply.example"]));
    let purchase = json!({"kind": "order-purchase-order", "id": PURCHASE_ORDER_ID});
    assert_eq!(request["attachments"], json!([purchase]));
    assert_eq!(request["about"], purchase);
    assert!(writes(&owner).is_empty());

    let id = proposal["id"].as_str().unwrap();
    let confirmation = format!("/v1/workspace/proposals/{id}/confirmation");
    let (status, result) = call(&gateway, "POST", &confirmation, TENANT).await;
    assert_eq!(status, 201, "{result}");
    let sent = writes(&owner);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&sent[0].body).unwrap(),
        *request
    );

    // The German shape finds the same order; without the mail grant nothing is prepared.
    let reader = Gateway::start_with_config(
        &[
            "procurement.purchase-order.read",
            "master-data.partner.read",
        ],
        config(&owner, None),
        None,
    )
    .await;
    let (_, body) = reader.ask("Bestellung 7 an den Lieferanten senden").await;
    assert!(body["proposal"].is_null(), "{body}");
    assert_eq!(
        body["answer"],
        "Du darfst keine Bestellungen per E-Mail senden; es fehlt documents.mail.send."
    );
}

#[tokio::test]
async fn a_lone_invoice_or_serial_number_opens_its_record() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    for (question, says, link) in [
        (
            "INV-00000012",
            "EUR 95.00 is open and overdue since 2026-12-20",
            Some("/v1/sales/invoices/00000000-0000-4000-8000-000000000101"),
        ),
        ("INV-00000099", "There is no invoice INV-00000099", None),
        (
            "PS-2026-0002",
            "is a delivered NM-1000",
            Some("/v1/inventory/instances/00000000-0000-4000-8000-0000000000c1"),
        ),
        (
            "PS-2026-0099",
            "no delivered product with this serial number",
            None,
        ),
    ] {
        let (_, body) = gateway.ask(question).await;
        let answer = body["answer"].as_str().unwrap_or_default();
        assert!(answer.contains(says), "{question}: {body}");
        assert_eq!(body["sources"][0]["api"].as_str(), link, "{body}");
    }
    assert!(writes(&owner).is_empty());
}

#[tokio::test]
async fn invoice_mail_requires_confirmation_for_the_resolved_customer() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let (_, body) = gateway.ask("Rechnung 13 an den Kunden senden").await;
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "invoice_mail", "{body}");
    let request = &proposal["request"]["body"];
    assert_eq!(request["to"], json!(["einkauf@works.example"]));
    assert_eq!(
        request["attachments"],
        json!([{"kind":"sales-invoice","id":"00000000-0000-4000-8000-000000000102"}])
    );
    assert_eq!(request["subject"], "Rechnung INV-00000013");
    assert!(writes(&owner).is_empty());
    let path = format!(
        "/v1/workspace/proposals/{}/confirmation",
        proposal["id"].as_str().unwrap()
    );
    let (status, result) = call(&gateway, "POST", &path, TENANT).await;
    assert_eq!(status, 201, "{result}");
    assert_eq!(writes(&owner).len(), 1);

    // Overdue: the customer is reminded of what is still open. Cancelled: nothing to send.
    let (_, body) = gateway.ask("Rechnung 12 an den Kunden senden").await;
    let request = &body["proposal"]["request"]["body"];
    assert_eq!(
        request["subject"], "Zahlungserinnerung zur Rechnung INV-00000012",
        "{body}"
    );
    let text = request["text"].as_str().unwrap();
    assert!(
        text.contains("war am 20.12.2026 fällig. Offen sind noch 95,00 €."),
        "{text}"
    );
    let (_, body) = gateway.ask("Rechnung 14 an den Kunden senden").await;
    assert!(body["proposal"].is_null(), "{body}");
    assert_eq!(body["answer"], "Rechnung INV-00000014 ist storniert.");
}

#[tokio::test]
async fn an_order_confirmation_is_mailed_to_the_customer() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let (_, body) = gateway
        .ask("Sende die Auftragsbestätigung zu SO-42 an den Kunden")
        .await;
    assert_eq!(
        body["answer"],
        "Auftragsbestätigung SO-00000042 als PDF an Synthetic Works (CUST-SYN) senden: \
         einkauf@works.example. Betreff: Auftragsbestätigung SO-00000042."
    );
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "sales_order_mail", "{body}");
    assert_eq!(proposal["request"]["path"], "/v1/documents/mail/outbound");
    let request = &proposal["request"]["body"];
    let order = json!({"kind": "sales-order", "id": ORDER_ID});
    assert_eq!(request["to"], json!(["einkauf@works.example"]));
    assert_eq!(request["attachments"], json!([order]));
    assert_eq!(request["about"], order);

    let (_, body) = gateway
        .ask("Send order confirmation SO-00000044 to the customer")
        .await;
    assert!(body["proposal"].is_null(), "{body}");
    assert_eq!(body["answer"], "Order SO-00000044 is cancelled.");
    assert!(writes(&owner).is_empty());
}

#[tokio::test]
async fn a_quotation_is_mailed_to_the_customer_only_after_confirmation() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let (status, body) = gateway
        .ask("Send quotation SQ-00000012 to the customer")
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["answer"],
        "Send quotation SQ-00000012 to Synthetic Works (CUST-SYN) at einkauf@works.example: \
         subject \"Angebot SQ-00000012\", with the quotation PDF attached. The mail goes out \
         from the company mailbox and is stored with the quotation."
    );
    let proposal = &body["proposal"];
    assert_eq!(proposal["command"], "quotation_mail", "{body}");
    assert_eq!(proposal["request"]["path"], "/v1/documents/mail/outbound");
    let request = &proposal["request"]["body"];
    assert_eq!(request["to"], json!(["einkauf@works.example"]));
    assert_eq!(request["subject"], "Angebot SQ-00000012");
    let quotation = json!({"kind": "sales-quotation", "id": QUOTATION_ID});
    assert_eq!(request["attachments"], json!([quotation]));
    assert_eq!(request["about"], quotation);
    assert!(writes(&owner).is_empty());

    let id = proposal["id"].as_str().unwrap();
    let confirmation = format!("/v1/workspace/proposals/{id}/confirmation");
    let (status, result) = call(&gateway, "POST", &confirmation, TENANT).await;
    assert_eq!(status, 201, "{result}");
    assert_eq!(result["result"]["service"], "documents");
    let sent = writes(&owner);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].headers["authorization"], BEARER);
    assert_eq!(
        serde_json::from_str::<Value>(&sent[0].body).unwrap(),
        *request
    );

    // Without the mail grant the missing permission is named and nothing is prepared.
    let reader = Gateway::start_with_config(
        &["sales.quotation.read", "master-data.partner.read"],
        config(&owner, None),
        None,
    )
    .await;
    let (_, body) = reader.ask("Angebot 12 an den Kunden senden").await;
    assert!(body["proposal"].is_null(), "{body}");
    assert_eq!(
        body["answer"],
        "Du darfst keine Angebote per E-Mail senden; es fehlt documents.mail.send."
    );
}

/// The owner request a proposal will send, without the ids each proposal draws afresh.
fn owner_request(body: &Value) -> Value {
    let mut request = body["proposal"]["request"].clone();
    if let Some(body) = request["body"].as_object_mut() {
        for fresh in ["id", "command_id", "order_id"] {
            body.remove(fresh);
        }
    }
    request
}

#[tokio::test]
async fn the_short_goal_one_sentences_prepare_the_same_proposals_without_a_model() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let request = |body: &Value| {
        assert_eq!(body["source"], "deterministic", "{body}");
        assert_eq!(body["proposal"]["status"], "pending", "{body}");
        (body["proposal"]["command"].clone(), owner_request(body))
    };
    for (short, long) in [
        (
            "Angebot Kunde Synthetic Works: 2× machines",
            "Create a quotation for 2 machines for customer Synthetic Works",
        ),
        (
            "Quotation customer Synthetic Works: 2× machines",
            "Create a quotation for 2 machines for customer Synthetic Works",
        ),
        (
            "Auftrag aus Angebot SQ-00000012",
            "Convert quotation SQ-00000012 into an order",
        ),
        (
            "Fehlteile für Auftrag 42 bestellen",
            "Order the missing parts for order 42",
        ),
        (
            "Order missing parts for order 42",
            "Order the missing parts for order 42",
        ),
        (
            "Wareneingang PO-00000007",
            "Receive purchase order PO-00000007",
        ),
        (
            "Goods receipt PO-00000007",
            "Receive purchase order PO-00000007",
        ),
        ("Auftrag 42 versenden", "Ship order 42"),
    ] {
        let (status, body) = gateway.ask(short).await;
        assert_eq!(status, 200, "{short}: {body}");
        let (_, expected) = gateway.ask(long).await;
        assert_eq!(request(&body), request(&expected), "{short}");
    }
    // The German sentences are answered in German.
    let (_, body) = gateway.ask("Auftrag 42 versenden").await;
    assert!(
        body["answer"]
            .as_str()
            .unwrap()
            .starts_with("Aus Auftrag SO-00000042 liefern"),
        "{body}"
    );
    assert!(writes(&owner).is_empty());
}

#[tokio::test]
async fn a_fixed_quotation_sentence_prepares_what_the_model_proposes() {
    let owner = owners(Arc::default()).await;
    let model = scripted(vec![
        tool(
            "partner_search",
            &json!({"role": "customer", "query": "Synthetic Works"}),
        ),
        tool("article_search", &json!({"query": "machine"})),
        tool(
            "propose_quotation",
            &json!({"customer": "Synthetic Works", "lines": [{"article": "NM-1000", "quantity": 2}]}),
        ),
    ])
    .await;
    let setup = Setup::new();
    let with_model = Gateway::start_with_config(
        &WRITERS,
        config(&owner, Some(setup.model(model.addr))),
        None,
    )
    .await;
    let (_, proposed) = with_model
        .ask("Synthetic Works wants two of our machines, please prepare an offer")
        .await;
    assert_eq!(proposed["source"], "model", "{proposed}");
    let without = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let (_, fixed) = without
        .ask("Quotation customer Synthetic Works: 2× machines")
        .await;
    assert_eq!(fixed["source"], "deterministic", "{fixed}");
    assert_eq!(
        fixed["proposal"]["command"],
        proposed["proposal"]["command"]
    );
    assert_eq!(owner_request(&fixed), owner_request(&proposed));
    assert_eq!(
        fixed["proposal"]["summary"],
        proposed["proposal"]["summary"]
    );
    assert!(writes(&owner).is_empty());
}

#[tokio::test]
async fn without_a_model_free_phrasing_is_answered_with_the_fixed_sentences() {
    let owner = owners(Arc::default()).await;
    let gateway = Gateway::start_with_config(&WRITERS, config(&owner, None), None).await;
    let (status, body) = gateway
        .ask("Synthetic Works wants two of our machines, please prepare an offer")
        .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(super::reason(&body), "model_disabled");
    assert_eq!(
        body["examples"],
        json!([
            "Quotation customer Example Ltd: 2× NM-1000",
            "Order from quotation SQ-00000012",
            "Order missing parts for order 42",
            "Goods receipt PO-00000007",
            "Ship order 42",
        ]),
        "{body}"
    );
    let (_, body) = gateway
        .ask("Bitte bereite für Synthetic Works ein Angebot über zwei Maschinen vor")
        .await;
    assert_eq!(super::reason(&body), "model_disabled");
    assert_eq!(
        body["examples"][0], "Angebot Kunde Beispiel GmbH: 2× NM-1000",
        "{body}"
    );
    assert_eq!(body["examples"][4], "Auftrag 42 versenden");

    // Only the sentences this person may use are named.
    let gateway = Gateway::start_with_config(
        &[
            "sales.order.read",
            "inventory.reservation.read",
            "inventory.shipment.write",
        ],
        config(&owner, None),
        None,
    )
    .await;
    let (_, body) = gateway
        .ask("Synthetic Works wants two of our machines, please prepare an offer")
        .await;
    assert_eq!(super::reason(&body), "model_disabled");
    assert_eq!(body["examples"], json!(["Ship order 42"]), "{body}");
    assert!(writes(&owner).is_empty());
}

#[tokio::test]
async fn a_number_written_differently_is_said() {
    let list = json!({"articles": [
        {"sku": "neu-xy.42", "name": "Sensor"}, {"sku": "neu-2", "name": "Halter"}]});
    for (tool, asked) in [
        ("propose_articles", &list),
        ("propose_article", &list["articles"][0]),
    ] {
        let body = prepared(tool, asked).await;
        let summary = body["proposal"]["summary"].as_str().unwrap();
        assert!(
            summary.contains("geschrieben: neu-xy.42 → NEU-XY-42."),
            "{body}"
        );
    }
    // The other spelling is the article that exists, not a second one.
    let again = json!({"articles": [{"sku": "NM.1000", "name": "Sensor"}]});
    let body = prepared("propose_articles", &again).await;
    assert!(body["proposal"].is_null(), "{body}");
    assert!(body.to_string().contains("NM.1000 → NM-1000"), "{body}");
}

#[tokio::test]
async fn class_attributes_and_tags_come_with_the_article() {
    let power = json!([{"name": "Nennleistung", "value": "2 kW"}]);
    let list = json!({"articles": [
        {"sku": "NEU-1", "name": "Antrieb", "class": "Motor", "attributes": power, "tags": ["#Neu"]},
        {"sku": "NM-1000", "attributes": power}]});
    let body = prepared("propose_articles", &list).await;
    let shown = &body["proposal"]["details"]["articles"];
    assert_eq!(shown[0]["class"], "Motor", "{body}");
    assert_eq!(shown[0]["tags"], json!(["Neu"]));
    assert!(shown[0]["existing"].is_null());
    assert!(shown[0]["class_stays"].is_null());
    // The person sees what the value was, and the class it belongs to.
    assert_eq!(shown[1]["existing"], true);
    assert_eq!(shown[1]["class"], "Motor");
    assert_eq!(shown[1]["class_stays"], true);
    assert_eq!(shown[1]["attributes"][0]["before"], "1.5 KW");
    assert_eq!(shown[1]["attributes"][0]["after"], "2 KW");

    // One article with a class goes the same way; a number nobody has needs a name.
    let one = json!({"sku": "NEU-1", "name": "Antrieb", "class": "Motor", "attributes": power});
    let body = prepared("propose_article", &one).await;
    assert_eq!(body["proposal"]["command"], "master_data_import", "{body}");
    let nameless = json!({"articles": [{"sku": "NEU-1", "class": "Motor"}]});
    let body = prepared("propose_articles", &nameless).await;
    assert!(body["proposal"].is_null(), "{body}");
}

#[tokio::test]
async fn an_existing_article_gets_its_supplier_price_and_lead_time() {
    let list = json!({"articles": [
        {"sku": "NM-1000", "purchase_price": "8.20", "supplier": "SUP-WORKS",
         "lead_time_days": 9, "sales_price": "20", "tags": ["Dreh", "Alt"]}]});
    let body = prepared("propose_articles", &list).await;
    let proposal = &body["proposal"];
    let shown = &proposal["details"]["articles"][0];
    assert_eq!(shown["existing"], true, "{body}");
    assert_eq!(shown["purchase"]["price"]["before"]["amount"], "7.5");
    assert_eq!(shown["purchase"]["price"]["after"]["amount"], "8.2");
    assert_eq!(shown["purchase"]["lead_time_days"]["after"], 9);
    // Only what is added, and a tag somebody uses already is not new.
    assert_eq!(shown["tags"], json!(["Dreh"]));
    let summary = proposal["summary"].as_str().unwrap();
    assert!(!summary.contains("noch niemand"), "{summary}");
    assert!(summary.contains("Verkaufspreise vorhandener"), "{summary}");
}

#[tokio::test]
async fn an_article_in_use_is_renamed_only_as_asked_and_says_where_it_is_used() {
    let list = json!({"articles": [{"sku": "NM-1000", "new_name": "Antriebseinheit"}]});
    let body = prepared("propose_articles", &list).await;
    let proposal = &body["proposal"];
    let shown = &proposal["details"]["articles"][0];
    assert_eq!(shown["name"], "Machine NM", "{body}");
    assert_eq!(shown["new_name"], "Antriebseinheit");
    let summary = proposal["summary"].as_str().unwrap();
    assert!(summary.contains("NM-1000 (LINE-1, LINE-2)"), "{summary}");
    assert!(summary.contains("behalten die alte"), "{summary}");

    // Another spelling beside other facts is no new name, and neither is the name it has.
    for article in [
        json!({"sku": "NM-1000", "name": "Antriebseinheit"}),
        json!({"sku": "NM-1000", "new_name": "Machine NM"}),
    ] {
        let body = prepared("propose_articles", &json!({"articles": [article]})).await;
        let shown = &body["proposal"]["details"]["articles"][0];
        assert!(shown["new_name"].is_null(), "{body}");
    }
}
