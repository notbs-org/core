//! A goal is polled by its response body. Dropping the body drops the in-flight
//! request and its admission permit; no worker continues to call tools.
use super::{Workspace, evaluate_goal};
use axum::{
    extract::Request,
    http::{HeaderMap, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use futures_util::{FutureExt, stream};
use nabs_owner_http::problem::Problem;
use serde::Serialize;
use std::{convert::Infallible, sync::Arc};
use tokio::sync::mpsc;

pub(super) fn requested(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|line| line.split(','))
        .any(|media| {
            let mut parts = media.split(';').map(str::trim);
            parts
                .next()
                .is_some_and(|s| s.eq_ignore_ascii_case("text/event-stream"))
                && parts
                    .filter_map(|p| p.split_once('='))
                    .filter(|(k, _)| k.trim().eq_ignore_ascii_case("q"))
                    .all(|(_, v)| v.trim().parse::<f32>().is_ok_and(|q| q > 0.0 && q <= 1.0))
        })
}

fn event(name: &'static str, value: impl Serialize) -> Event {
    Event::default()
        .event(name)
        .json_data(value)
        .unwrap_or_else(|_| {
            Event::default()
                .event("error")
                .data(r#"{"type":"about:blank","title":"Internal Server Error","status":500}"#)
        })
}

pub(super) fn stream(workspace: Arc<Workspace>, request: Request) -> Response {
    let (sender, receiver) = mpsc::channel(1);
    let work = async move {
        let progress = Progress(Some(sender.clone()));
        let last = match evaluate_goal(workspace, request, progress).await {
            Ok(answer) => event("result", answer.0),
            Err(status) => event("error", Problem::new(status)),
        };
        let _ = sender.send(last).await;
    };
    let body = stream::unfold(
        (Box::pin(work.fuse()), receiver),
        |(mut work, mut receiver)| async move {
            let next = tokio::select! {
                biased;
                message = receiver.recv() => message,
                () = &mut work => receiver.recv().await,
            };
            next.map(|message| (Ok::<_, Infallible>(message), (work, receiver)))
        },
    );
    // Comments while the model thinks keep idle-timing proxies from closing the stream.
    Sse::new(body)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[derive(Default)]
pub(super) struct Progress(Option<mpsc::Sender<Event>>);

#[derive(Serialize)]
struct Step {
    id: String,
    kind: &'static str,
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    count: Option<usize>,
}

// Map only known names. A typed tool may come from an independently updated owner.
fn kind(tool: &str) -> &'static str {
    match tool {
        "article_search"
        | "article_by_sku"
        | "article_get"
        | "article_prices"
        | "check_article_delivery" => "search_articles",
        "partner_search" | "partner_get" => "search_partners",
        "search_documents" => "read_documents",
        "stock_below"
        | "stock_age"
        | "stock_count_effect"
        | "article_stock"
        | "article_stock_detail"
        | "bin_usage"
        | "kanban_points"
        | "check_reorder" => "read_stock",
        "sales_order_by_number"
        | "open_quotations"
        | "overdue_orders"
        | "orders_to_bill"
        | "recurring_invoices"
        | "orders_at_risk"
        | "order_availability"
        | "order_shipments"
        | "quotation_by_number"
        | "sales_order_stage"
        | "check_order"
        | "check_order_on_day"
        | "check_quotation_delivery"
        | "check_ready_to_ship"
        | "check_assembly"
        | "check_what_to_bill" => "read_orders",
        "order_purchase_orders"
        | "late_purchase_orders"
        | "purchase_order_by_number"
        | "purchase_order_receipts"
        | "open_po_lines"
        | "goods_received"
        | "supplier_reliability"
        | "open_supplier_invoices"
        | "supplier_invoices_to_check"
        | "supplier_invoice_by_number" => "read_purchases",
        _ => "working",
    }
}

impl Progress {
    pub(super) async fn start(&self, id: u8, tool: Option<&str>) -> Running<'_> {
        let step = Step {
            id: id.to_string(),
            kind: tool.map_or("prepare_proposal", kind),
            state: "running",
            count: None,
        };
        if let Some(tx) = &self.0 {
            let _ = tx.send(event("step", &step)).await;
        }
        Running {
            progress: self,
            step,
        }
    }
}

pub(super) struct Running<'a> {
    progress: &'a Progress,
    step: Step,
}

impl Running<'_> {
    pub(super) async fn done(mut self, count: Option<usize>) {
        if let Some(tx) = &self.progress.0 {
            self.step.state = "done";
            self.step.count = count;
            let _ = tx.send(event("step", self.step)).await;
        }
    }
}
