//! The public routes: the built-in payment page, checkout, a client-side
//! confirmation, the return from a provider's page, the gateways' webhooks,
//! and while the invoices switch is on, the guest invoice lookup. `{hash}` is
//! a charge's.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use laterite_admin::axum::body::Bytes;
use laterite_admin::axum::extract::{Form, Path};
use laterite_admin::axum::http::{header, HeaderMap, StatusCode};
use laterite_admin::axum::response::{Html, IntoResponse, Response};
use laterite_admin::axum::routing::{get, post};
use laterite_admin::axum::Router;
use laterite_admin::routes::{PublicRoute, PublicRouteReg, RouteCtx};
use laterite_admin::AdminRegistry;
use laterite_core::extension::{ExtensionError, ExtensionReg};
use laterite_core::serde_json::{json, Value};
use laterite_core::Registry;

use crate::flow::{self, FlowCx, FlowError, PayState};
use crate::gateway::Gateways;
use crate::invoices;
use crate::money;
use crate::settings::PaySettings;
use crate::store;

/// Where the pay routes mount.
pub const PATH: &str = "/pay";

/// Where gateways deliver webhooks: `/pay/webhooks/{gateway}` and
/// `/pay/webhooks/{gateway}/{name}`.
pub const WEBHOOKS: &str = "/pay/webhooks";

pub(crate) fn register(registry: &mut Registry) {
    registry.add_public_route(PublicRouteReg::new(PATH, Arc::new(Pages)));
    registry
        .add_public_route(PublicRouteReg::new(WEBHOOKS, Arc::new(Webhooks)).skip_origin_check());
}

fn gateways(ctx: &RouteCtx) -> Gateways {
    Gateways::from_registered(ctx.contributions::<ExtensionReg>())
}

fn flow_cx<'a>(ctx: &'a RouteCtx, gateways: &'a Gateways) -> FlowCx<'a> {
    FlowCx::new(ctx.db(), gateways)
        .events(ctx.events())
        .queue(ctx.queue())
}

/// Whether the caller is a script that wants JSON back.
fn wants_json(headers: &HeaderMap) -> bool {
    let has = |name: header::HeaderName, needle: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains(needle))
    };
    has(header::ACCEPT, "application/json")
        || headers
            .get("x-requested-with")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("fetch"))
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        value.to_string(),
    )
        .into_response()
}

fn see_other(to: &str) -> Response {
    (StatusCode::SEE_OTHER, [(header::LOCATION, to.to_string())]).into_response()
}

/// An absolute address for `path` on this site; a full URL is kept.
fn absolute(ctx: &RouteCtx, path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else {
        format!("{}{path}", ctx.base_url().trim_end_matches('/'))
    }
}

/// Escapes text for HTML.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// A plain page with `body`, for the built-in screens.
fn page(status: StatusCode, title: &str, body: &str) -> Response {
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>{}</title></head><body><main class=\"pay\">{body}</main></body></html>",
        escape(title)
    );
    (
        status,
        [(header::CACHE_CONTROL, "private, no-store")],
        Html(html),
    )
        .into_response()
}

fn unavailable(json: bool) -> Response {
    let words = "This payment method is not available right now. Please try again shortly or choose another.";
    if json {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": "unavailable", "message": words }),
        );
    }
    page(
        StatusCode::SERVICE_UNAVAILABLE,
        "Payment unavailable",
        &format!("<p>{}</p>", escape(words)),
    )
}

fn failure(e: FlowError, json: bool, back: &str) -> Response {
    let (status, code, words) = match &e {
        FlowError::NotFound | FlowError::UnknownGateway(_) => {
            (StatusCode::NOT_FOUND, "not_found", "Not found.".to_string())
        }
        FlowError::NotPayable(_) | FlowError::Submitted => {
            if !json {
                return see_other(back);
            }
            (StatusCode::CONFLICT, "not_payable", e.to_string())
        }
        FlowError::Gateway(ExtensionError::Refused { code, message }) => {
            if code == "not_configured" {
                tracing::error!(error = %message, "a payment method is enabled but its gateway is not configured");
                return unavailable(json);
            }
            (StatusCode::UNPROCESSABLE_ENTITY, "refused", message.clone())
        }
        FlowError::Gateway(other) => {
            tracing::error!(error = %other, "a payment gateway did not answer");
            return unavailable(json);
        }
        FlowError::Pay(_) | FlowError::Db(_) => {
            tracing::error!(error = %e, "a payment could not be recorded");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed",
                "Something went wrong.".to_string(),
            )
        }
    };
    if json {
        json_response(status, json!({ "error": code, "message": words }))
    } else {
        page(status, "Payment", &format!("<p>{}</p>", escape(&words)))
    }
}

struct Pages;

impl PublicRoute for Pages {
    fn mount(&self, ctx: &RouteCtx) -> Router {
        crate::install_gateways(gateways(ctx));
        let (show_cx, checkout_cx, confirm_cx, return_cx, lookup_cx) = (
            ctx.clone(),
            ctx.clone(),
            ctx.clone(),
            ctx.clone(),
            ctx.clone(),
        );
        Router::new()
            .route(
                "/lookup",
                post(
                    move |headers: HeaderMap, Form(form): Form<HashMap<String, String>>| {
                        let ctx = lookup_cx.clone();
                        async move { lookup(&ctx, &headers, &form).await }
                    },
                ),
            )
            .route(
                "/{hash}",
                get(move |Path(hash): Path<String>| {
                    let ctx = show_cx.clone();
                    async move { show(&ctx, &hash).await }
                }),
            )
            .route(
                "/{hash}/checkout/{gateway}",
                post(
                    move |Path((hash, gateway)): Path<(String, String)>, headers: HeaderMap| {
                        let ctx = checkout_cx.clone();
                        async move { checkout(&ctx, &hash, &gateway, &headers).await }
                    },
                ),
            )
            .route(
                "/{hash}/confirm/{gateway}",
                post(
                    move |Path((hash, gateway)): Path<(String, String)>,
                          headers: HeaderMap,
                          Form(form): Form<BTreeMap<String, String>>| {
                        let ctx = confirm_cx.clone();
                        async move { confirm(&ctx, &hash, &gateway, &headers, form).await }
                    },
                ),
            )
            .route(
                "/{hash}/return",
                get(move |Path(hash): Path<String>| {
                    let ctx = return_cx.clone();
                    async move { came_back(&ctx, &hash).await }
                }),
            )
    }
}

async fn checkout(ctx: &RouteCtx, hash: &str, gateway: &str, headers: &HeaderMap) -> Response {
    let json = wants_json(headers);
    let settings = PaySettings::load(ctx.db()).await;
    let page_url = settings.payment_url(hash);
    let return_url = absolute(ctx, &format!("{PATH}/{hash}/return"));
    let cancel_url = absolute(ctx, &page_url);
    let gateways = gateways(ctx);
    let cx = flow_cx(ctx, &gateways);
    match flow::checkout(&cx, hash, gateway, &return_url, &cancel_url).await {
        Ok(started) => {
            if json {
                return json_response(
                    StatusCode::OK,
                    json!({
                        "redirect": started.redirect,
                        "client": started.client,
                        "reference": started.reference,
                        "confirm_action": format!("{PATH}/{hash}/confirm/{gateway}"),
                    }),
                );
            }
            match started.redirect {
                Some(to) => see_other(&to),
                // A client-side checkout: the payment page hands the theme's
                // script the payload.
                None => see_other(&page_url),
            }
        }
        Err(e) => failure(e, json, &page_url),
    }
}

async fn confirm(
    ctx: &RouteCtx,
    hash: &str,
    gateway: &str,
    headers: &HeaderMap,
    fields: BTreeMap<String, String>,
) -> Response {
    let json = wants_json(headers);
    let page_url = PaySettings::load(ctx.db()).await.payment_url(hash);
    let gateways = gateways(ctx);
    let cx = flow_cx(ctx, &gateways);
    match flow::confirm(&cx, hash, gateway, fields).await {
        Ok(recorded) if json => json_response(
            StatusCode::OK,
            json!({ "status": recorded.status.as_str(), "redirect": page_url }),
        ),
        Ok(_) => see_other(&page_url),
        Err(e) => failure(e, json, &page_url),
    }
}

/// The customer is back from the provider's page: the gateways are asked
/// about the pending payments, and the customer goes on to the charge's
/// return address or its payment page.
async fn came_back(ctx: &RouteCtx, hash: &str) -> Response {
    let gateways = gateways(ctx);
    let cx = flow_cx(ctx, &gateways);
    match flow::check_pending(&cx, hash).await {
        Ok(charge) => see_other(&PaySettings::load(ctx.db()).await.after_payment(&charge)),
        Err(e) => failure(e, false, PATH),
    }
}

/// A guest finds an open invoice by its number and their email. A mismatch
/// says the same whether or not an invoice has that number. Not found while
/// the invoices switch is off.
async fn lookup(ctx: &RouteCtx, headers: &HeaderMap, form: &HashMap<String, String>) -> Response {
    if !laterite_admin::switches::is_on(ctx.db(), crate::INVOICES).await {
        return StatusCode::NOT_FOUND.into_response();
    }
    let json = wants_json(headers);
    let field = |k: &str| {
        form.get(k)
            .map(|v| v.trim().to_string())
            .unwrap_or_default()
    };
    let (number, email) = (field("number"), field("email"));
    let found = match invoices::lookup(ctx.db(), &number, &email).await {
        Ok(Some(invoice)) => match invoice.charge_id {
            Some(id) => store::charge(ctx.db(), id)
                .await
                .map(|c| c.map(|c| (invoice, c.hash))),
            None => Ok(None),
        },
        Ok(None) => Ok(None),
        Err(e) => Err(e),
    };
    match found {
        Ok(Some((invoice, charge_hash))) => {
            let settings = PaySettings::load(ctx.db()).await;
            let to = settings
                .invoice_url(&invoice.hash)
                .unwrap_or_else(|| settings.payment_url(&charge_hash));
            if json {
                json_response(StatusCode::OK, json!({ "redirect": to }))
            } else {
                see_other(&to)
            }
        }
        Ok(None) => {
            let words = "No unpaid invoice has that number and email address.";
            if json {
                return json_response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    json!({ "errors": { "email": words } }),
                );
            }
            page(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Find your invoice",
                &lookup_form(&number, &email, Some(words)),
            )
        }
        Err(e) => {
            tracing::error!(error = %e, "an invoice could not be looked up");
            page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Find your invoice",
                "<p>Something went wrong.</p>",
            )
        }
    }
}

fn lookup_form(number: &str, email: &str, error: Option<&str>) -> String {
    let error = error
        .map(|e| {
            format!(
                "<p class=\"pay-error\" id=\"pay-lookup-error\" role=\"alert\">{}</p>",
                escape(e)
            )
        })
        .unwrap_or_default();
    format!(
        "<h1>Find your invoice</h1><form method=\"post\" action=\"{PATH}/lookup\"><p><label for=\"pay-number\">Invoice number</label><input id=\"pay-number\" name=\"number\" value=\"{}\" required></p><p><label for=\"pay-email\">Email address</label><input id=\"pay-email\" type=\"email\" name=\"email\" value=\"{}\" required aria-describedby=\"pay-lookup-error\"></p>{error}<p><button type=\"submit\">Find</button></p></form>",
        escape(number),
        escape(email)
    )
}

/// The built-in payment page, for a site with no payment page of its own.
async fn show(ctx: &RouteCtx, hash: &str) -> Response {
    let gateways = gateways(ctx);
    let view = match crate::site::view(ctx.db(), &gateways, hash).await {
        Ok(Some(view)) => view,
        Ok(None) => return page(StatusCode::NOT_FOUND, "Payment", "<p>Not found.</p>"),
        Err(e) => {
            tracing::error!(error = %e, "a charge could not be read");
            return page(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Payment",
                "<p>Something went wrong.</p>",
            );
        }
    };
    let charge = &view.charge;
    let mut body = format!("<h1>{}</h1>", escape(&charge.description));
    if !charge.lines.is_empty() {
        body.push_str("<table><thead><tr><th scope=\"col\">Item</th><th scope=\"col\">Quantity</th><th scope=\"col\">Price</th><th scope=\"col\">Total</th></tr></thead><tbody>");
        for line in &charge.lines {
            body.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                escape(&line.description),
                line.quantity,
                escape(&money::display(line.unit_amount, &charge.currency)),
                escape(&money::display(line.total(), &charge.currency)),
            ));
        }
        body.push_str("</tbody></table>");
    }
    body.push_str(&format!(
        "<p><strong>Total: {}</strong></p>",
        escape(&money::display(charge.amount, &charge.currency))
    ));
    match view.state {
        PayState::Paid => body.push_str("<p class=\"pay-state\">Paid. Thank you.</p>"),
        PayState::Submitted => body.push_str(
            "<p class=\"pay-state\">Your payment was submitted and is being confirmed. This page shows it as paid once it is.</p>",
        ),
        PayState::Refunded => body.push_str("<p class=\"pay-state\">Refunded.</p>"),
        PayState::Void => body.push_str("<p class=\"pay-state\">This payment was cancelled.</p>"),
        PayState::Unpaid | PayState::Checkout => {
            if view.methods.is_empty() {
                body.push_str("<p class=\"pay-state\">No payment method is available right now.</p>");
            }
            for method in &view.methods {
                body.push_str(&format!(
                    "<form method=\"post\" action=\"{}\"><button type=\"submit\">{}</button></form>",
                    escape(&method.action),
                    escape(&method.label)
                ));
            }
        }
    }
    page(StatusCode::OK, &charge.description, &body)
}

struct Webhooks;

impl PublicRoute for Webhooks {
    fn mount(&self, ctx: &RouteCtx) -> Router {
        let (plain_cx, named_cx) = (ctx.clone(), ctx.clone());
        Router::new()
            .route(
                "/{gateway}",
                post(
                    move |Path(gateway): Path<String>, headers: HeaderMap, body: Bytes| {
                        let ctx = plain_cx.clone();
                        async move { receive(&ctx, &gateway, "", &headers, &body).await }
                    },
                ),
            )
            .route(
                "/{gateway}/{name}",
                post(
                    move |Path((gateway, name)): Path<(String, String)>,
                          headers: HeaderMap,
                          body: Bytes| {
                        let ctx = named_cx.clone();
                        async move { receive(&ctx, &gateway, &name, &headers, &body).await }
                    },
                ),
            )
    }
}

/// A gateway's delivery: 200 once every report is recorded, 400 when the
/// gateway refuses it (a bad signature), 404 for a gateway nobody
/// registered, 503 when it should be sent again.
async fn receive(
    ctx: &RouteCtx,
    gateway: &str,
    name: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Response {
    let headers: BTreeMap<String, String> = headers
        .iter()
        .filter_map(|(k, v)| {
            Some((
                k.as_str().to_ascii_lowercase(),
                v.to_str().ok()?.to_string(),
            ))
        })
        .collect();
    let body = String::from_utf8_lossy(body).into_owned();
    let gateways = gateways(ctx);
    let cx = flow_cx(ctx, &gateways);
    match flow::webhook(&cx, gateway, name, headers, body).await {
        Ok(_) => StatusCode::OK.into_response(),
        Err(FlowError::UnknownGateway(_)) => StatusCode::NOT_FOUND.into_response(),
        Err(FlowError::Gateway(ExtensionError::Refused { code, message })) => {
            tracing::warn!(gateway, code, error = %message, "a payment webhook was refused");
            StatusCode::BAD_REQUEST.into_response()
        }
        Err(FlowError::Gateway(ExtensionError::Unsupported)) => {
            StatusCode::NOT_FOUND.into_response()
        }
        Err(FlowError::Pay(store::PayError::Invalid(why))) => {
            tracing::warn!(gateway, error = %why, "a payment webhook reported what Pay cannot take");
            StatusCode::BAD_REQUEST.into_response()
        }
        Err(FlowError::Gateway(ExtensionError::Shape(why))) => {
            tracing::warn!(gateway, error = %why, "a payment webhook did not read");
            StatusCode::BAD_REQUEST.into_response()
        }
        Err(e) => {
            tracing::error!(gateway, error = %e, "a payment webhook could not be recorded");
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
    }
}
