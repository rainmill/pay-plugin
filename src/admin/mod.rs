//! The admin: charges, invoices and payment methods as descriptors, and the
//! pages behind a charge or an invoice row: its lines, payments and status
//! log, with recording an offline payment and voiding.

use std::collections::HashMap;
use std::sync::Arc;

use laterite_admin::axum::extract::{Form, Path};
use laterite_admin::axum::http::{header, HeaderMap, StatusCode};
use laterite_admin::axum::response::{IntoResponse, Response};
use laterite_admin::axum::routing::{get, post};
use laterite_admin::axum::{Extension, Router};
use laterite_admin::html::Markup;
use laterite_admin::list::{CellCx, CellVm, ColumnType, ColumnTypeReg};
use laterite_admin::options::{OptionCx, OptionEntry, OptionError, OptionSource, OptionSourceReg};
use laterite_admin::routes::{RouteCtx, Screen, ScreenReg};
use laterite_admin::{
    AdminRegistry, AuthenticatedUser, FlashLevel, PageHead, SessionHandle, Shell,
};
use laterite_core::strata::async_trait;
use laterite_core::{t, Db, Registry, Text};

use crate::gateway::MANUAL;
use crate::invoices::{self, InvoiceStatus};
use crate::money;
use crate::public::escape;
use crate::store::{self, LogEntry, PayError, PaymentKind, PaymentReport, PaymentState};

/// Seeing charges, recording offline payments and voiding charges.
pub const CHARGES: &str = "rainmill.pay.charges";
/// Seeing and voiding invoices.
pub const INVOICES: &str = "rainmill.pay.invoices";
/// Managing payment methods and the payment settings.
pub const METHODS: &str = "rainmill.pay.methods";
/// The option source listing the registered gateways.
pub const GATEWAY_OPTIONS: &str = "rainmill.pay.gateways";
/// The column type showing an amount in minor units in its row's currency.
pub const AMOUNT_COLUMN: &str = "rainmill.pay.amount";

/// The invoices resource, registered when invoices are on.
const INVOICES_DESCRIPTOR: &str = "optional/invoices.yaml";

pub(crate) fn register(registry: &mut Registry, invoices: bool) {
    registry.add_screen(ScreenReg::new("/charge", CHARGES, Arc::new(ChargePages)));
    registry.add_option_source(OptionSourceReg::new(
        GATEWAY_OPTIONS,
        Arc::new(GatewayOptions),
    ));
    registry.add(ColumnTypeReg::new(Arc::new(AmountColumn)));
    if invoices {
        registry.add_screen(ScreenReg::new("/invoice", INVOICES, Arc::new(InvoicePages)));
        let text = crate::manifest()
            .descriptors()
            .iter()
            .find(|(file, _)| *file == INVOICES_DESCRIPTOR)
            .map(|(_, text)| *text)
            .expect("descriptors/optional/invoices.yaml is embedded");
        let resource = laterite_admin::descriptor::from_yaml(
            text,
            &format!("descriptors/{INVOICES_DESCRIPTOR}"),
        )
        .unwrap_or_else(|e| panic!("rainmill.pay: {e}"));
        registry.add_resource(resource);
    }
}

/// The registered gateways, for a payment method's Gateway field.
struct GatewayOptions;

#[async_trait]
impl OptionSource for GatewayOptions {
    async fn options(&self, _db: &Db, cx: &OptionCx<'_>) -> Result<Vec<OptionEntry>, OptionError> {
        let mut choices: Vec<OptionEntry> = crate::installed_gateways()
            .list()
            .into_iter()
            .map(|(code, label)| {
                let label = cx.i18n.t(&label);
                OptionEntry::new(code.clone(), label).note(code)
            })
            .collect();
        // A method for a gateway no longer installed keeps its value.
        if !cx.value.is_empty() && !choices.iter().any(|c| c.value == cx.value) {
            choices.push(OptionEntry::new(cx.value, cx.value));
        }
        Ok(choices)
    }
}

/// An amount stored in minor units, shown with the decimals of the row's
/// `currency` column (two when the list does not show one).
struct AmountColumn;

impl ColumnType for AmountColumn {
    fn view_key(&self) -> &'static str {
        AMOUNT_COLUMN
    }

    fn option_keys(&self) -> Option<Vec<&'static str>> {
        Some(Vec::new())
    }

    fn view_model(&self, cx: &CellCx<'_>) -> CellVm {
        let currency = cx.field("currency").unwrap_or("");
        let display = match cx.value.trim().parse::<i64>() {
            Ok(minor) => money::format(minor, currency),
            Err(_) => String::new(),
        };
        CellVm {
            view_key: AMOUNT_COLUMN.to_string(),
            value: cx.value.to_string(),
            display,
            data: laterite_core::serde_json::Value::Null,
        }
    }

    fn render_default(&self, vm: &CellVm) -> Markup {
        Markup::raw_unchecked(escape(&vm.display))
    }
}

fn admin(ctx: &RouteCtx) -> String {
    ctx.admin_path().trim_end_matches('/').to_string()
}

fn redirect(to: String, headers: &HeaderMap) -> Response {
    if headers.contains_key("hx-request") {
        ([("HX-Redirect", to)], StatusCode::NO_CONTENT).into_response()
    } else {
        (StatusCode::SEE_OTHER, [(header::LOCATION, to)]).into_response()
    }
}

fn failed(e: impl std::fmt::Display) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
}

/// A table of `rows` under `heads`, each cell already escaped.
fn table(shell: &Shell, heads: &[&str], rows: &[Vec<String>], empty: &str) -> String {
    if rows.is_empty() {
        return format!("<p class=\"lat-note\">{}</p>", escape(&shell.t(empty)));
    }
    let mut html =
        String::from("<div class=\"lat-tablewrap\"><table class=\"lat-table\"><thead><tr>");
    for head in heads {
        html.push_str(&format!(
            "<th scope=\"col\">{}</th>",
            escape(&shell.t(head))
        ));
    }
    html.push_str("</tr></thead><tbody>");
    for row in rows {
        html.push_str("<tr>");
        for cell in row {
            html.push_str(&format!("<td>{cell}</td>"));
        }
        html.push_str("</tr>");
    }
    html.push_str("</tbody></table></div>");
    html
}

fn card(shell: &Shell, heading: &str, inner: &str) -> String {
    format!(
        "<div class=\"lat-card\" style=\"padding:18px 20px;margin-bottom:16px\"><h3 class=\"lat-field__heading\">{}</h3>{inner}</div>",
        escape(&shell.t(heading))
    )
}

fn log_rows(log: &[LogEntry]) -> Vec<Vec<String>> {
    log.iter()
        .map(|e| {
            vec![
                escape(&e.created_at),
                escape(&e.status),
                escape(&e.comment),
                escape(&e.actor),
            ]
        })
        .collect()
}

fn facts(rows: &[(String, String)]) -> String {
    let mut html = String::from("<div class=\"lat-fields\">");
    for (label, value) in rows {
        html.push_str(&format!(
            "<div class=\"lat-field lat-field--3\"><span class=\"lat-field__label\">{}</span><p>{}</p></div>",
            escape(label),
            value
        ));
    }
    html.push_str("</div>");
    html
}

/// The page behind a charge row.
struct ChargePages;

impl Screen for ChargePages {
    fn mount(&self, ctx: &RouteCtx) -> Router {
        let (page_cx, pay_cx, void_cx) = (ctx.clone(), ctx.clone(), ctx.clone());
        Router::new()
            .route(
                "/{id}",
                get(
                    move |Path(id): Path<i64>, Extension(shell): Extension<Shell>| {
                        let ctx = page_cx.clone();
                        async move { charge_page(&ctx, id, shell).await }
                    },
                ),
            )
            .route(
                "/{id}/payment",
                post(
                    move |Path(id): Path<i64>,
                          Extension(shell): Extension<Shell>,
                          Extension(user): Extension<AuthenticatedUser>,
                          Extension(session): Extension<SessionHandle>,
                          headers: HeaderMap,
                          Form(form): Form<HashMap<String, String>>| {
                        let ctx = pay_cx.clone();
                        async move {
                            record_offline(&ctx, id, &shell, &user, &session, &form).await;
                            redirect(
                                format!("{}/rainmill/pay/charge/{id}", admin(&ctx)),
                                &headers,
                            )
                        }
                    },
                ),
            )
            .route(
                "/{id}/void",
                post(
                    move |Path(id): Path<i64>,
                          Extension(shell): Extension<Shell>,
                          Extension(user): Extension<AuthenticatedUser>,
                          Extension(session): Extension<SessionHandle>,
                          headers: HeaderMap,
                          Form(form): Form<HashMap<String, String>>| {
                        let ctx = void_cx.clone();
                        async move {
                            let comment = form.get("comment").cloned().unwrap_or_default();
                            match store::void_charge(ctx.db(), id, &comment, shell.username()).await
                            {
                                Ok(()) => {
                                    ctx.audit(
                                        &user,
                                        "rainmill.pay.charge.void",
                                        Some("pay_charges"),
                                        Some(&id.to_string()),
                                        None,
                                        Some(&comment),
                                    )
                                    .await;
                                    session.push_flash(
                                        FlashLevel::Success,
                                        t!("The charge was voided."),
                                    );
                                }
                                Err(e) => session
                                    .push_flash(FlashLevel::Error, Text::dynamic(e.to_string())),
                            }
                            redirect(
                                format!("{}/rainmill/pay/charge/{id}", admin(&ctx)),
                                &headers,
                            )
                        }
                    },
                ),
            )
    }
}

/// Records an offline payment of a charge through the built-in gateway.
async fn record_offline(
    ctx: &RouteCtx,
    id: i64,
    shell: &Shell,
    user: &AuthenticatedUser,
    session: &SessionHandle,
    form: &HashMap<String, String>,
) {
    let Ok(Some(charge)) = store::charge(ctx.db(), id).await else {
        session.push_flash(FlashLevel::Error, t!("The charge was not found."));
        return;
    };
    let field = |k: &str| {
        form.get(k)
            .map(|v| v.trim().to_string())
            .unwrap_or_default()
    };
    let Some(amount) = money::parse(&field("amount"), &charge.currency).filter(|a| *a > 0) else {
        session.push_flash(FlashLevel::Error, t!("Enter the amount received."));
        return;
    };
    let reference = match field("reference") {
        r if r.is_empty() => format!("offline-{}", &store::random_hash()[..12]),
        r => r,
    };
    let report = PaymentReport::new(
        reference.clone(),
        PaymentState::Succeeded,
        amount,
        charge.currency.clone(),
    )
    .charge(charge.hash.clone());
    match store::record_payment(
        ctx.db(),
        Some(ctx.events()),
        MANUAL,
        &report,
        shell.username(),
    )
    .await
    {
        Ok(recorded) if recorded.changed => {
            ctx.audit(
                user,
                "rainmill.pay.charge.payment",
                Some("pay_charges"),
                Some(&id.to_string()),
                Some(&charge.description),
                Some(&format!(
                    "{} ({reference})",
                    money::display(amount, &charge.currency)
                )),
            )
            .await;
            session.push_flash(FlashLevel::Success, t!("The payment was recorded."));
        }
        Ok(_) => session.push_flash(FlashLevel::Info, t!("That payment was already recorded.")),
        Err(e) => session.push_flash(FlashLevel::Error, Text::dynamic(e.to_string())),
    }
}

async fn charge_page(ctx: &RouteCtx, id: i64, shell: Shell) -> Response {
    let charge = match store::charge(ctx.db(), id).await {
        Ok(Some(c)) => c,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return failed(e),
    };
    let (payments, log) = match (
        store::payments(ctx.db(), id).await,
        store::charge_log(ctx.db(), id).await,
    ) {
        (Ok(p), Ok(l)) => (p, l),
        (Err(e), _) | (_, Err(e)) => return failed(e),
    };
    let cur = charge.currency.clone();
    let show = |minor: i64| escape(&money::display(minor, &cur));
    let payable = charge
        .payable
        .as_ref()
        .map(|p| escape(&format!("{} {}", p.kind, p.key)))
        .unwrap_or_default();
    let mut body = card(
        &shell,
        "Charge",
        &facts(&[
            (shell.t("Status"), escape(charge.status.as_str())),
            (shell.t("Amount"), show(charge.amount)),
            (shell.t("Tax reported"), show(charge.tax)),
            (shell.t("For"), payable),
            (
                shell.t("Customer"),
                escape(&format!(
                    "{} {}",
                    charge.customer.name, charge.customer.email
                )),
            ),
            (
                shell.t("Gateway"),
                escape(charge.gateway.as_deref().unwrap_or("")),
            ),
            (shell.t("Created"), escape(&charge.created_at)),
            (
                shell.t("Paid"),
                escape(charge.paid_at.as_deref().unwrap_or("")),
            ),
        ]),
    );
    let lines: Vec<Vec<String>> = charge
        .lines
        .iter()
        .map(|l| {
            vec![
                escape(&l.description),
                l.quantity.to_string(),
                show(l.unit_amount),
                show(l.total()),
            ]
        })
        .collect();
    if !lines.is_empty() {
        body.push_str(&card(
            &shell,
            "Lines",
            &table(
                &shell,
                &["Item", "Quantity", "Price", "Total"],
                &lines,
                "No lines.",
            ),
        ));
    }
    let rows: Vec<Vec<String>> = payments
        .iter()
        .map(|p| {
            vec![
                escape(&p.created_at),
                escape(&p.gateway),
                escape(&p.reference),
                escape(if p.kind == PaymentKind::Refund {
                    "refund"
                } else {
                    "payment"
                }),
                escape(p.state.as_str()),
                escape(&money::display(p.amount, &p.currency)),
                escape(&format!(
                    "{} {}",
                    p.checks,
                    p.checked_at.as_deref().unwrap_or("")
                )),
            ]
        })
        .collect();
    body.push_str(&card(
        &shell,
        "Payments",
        &table(
            &shell,
            &[
                "When",
                "Gateway",
                "Reference",
                "Kind",
                "State",
                "Amount",
                "Checks",
            ],
            &rows,
            "No payments yet.",
        ),
    ));
    body.push_str(&card(
        &shell,
        "Status log",
        &table(
            &shell,
            &["When", "Status", "Comment", "By"],
            &log_rows(&log),
            "No changes yet.",
        ),
    ));
    let base = format!("{}/rainmill/pay/charge/{id}", admin(ctx));
    if charge.status.payable() {
        body.push_str(&format!(
            r#"<div class="lat-card lat-card--form"><h3 class="lat-field__heading">{heading}</h3><form method="post" action="{base}/payment" data-lat-widget="form"><input type="hidden" name="_csrf" value="{csrf}"><div class="lat-fields">
<div class="lat-field lat-field--4"><label class="lat-field__label" for="pay-amount">{l_amount}<span class="lat-field__req">*</span></label><input class="lat-input" id="pay-amount" name="amount" value="{amount}" required inputmode="decimal"><p class="lat-field__help">{h_amount}</p></div>
<div class="lat-field lat-field--8"><label class="lat-field__label" for="pay-reference">{l_reference}</label><input class="lat-input" id="pay-reference" name="reference"><p class="lat-field__help">{h_reference}</p></div>
</div><div class="lat-actions"><button class="lat-btn lat-btn--primary" type="submit">{l_record}</button></div></form></div>
<div class="lat-card lat-card--form"><h3 class="lat-field__heading">{void_heading}</h3><form method="post" action="{base}/void" data-lat-widget="form"><input type="hidden" name="_csrf" value="{csrf}"><div class="lat-fields"><div class="lat-field"><label class="lat-field__label" for="pay-void-comment">{l_comment}</label><input class="lat-input" id="pay-void-comment" name="comment"></div></div><div class="lat-actions"><button class="lat-btn lat-btn--danger" type="submit" data-lat-confirm="{confirm}">{l_void}</button></div></form></div>"#,
            heading = escape(&shell.t("Record an offline payment")),
            base = escape(&base),
            csrf = escape(shell.csrf_token()),
            l_amount = escape(&shell.t("Amount received")),
            amount = escape(&money::format(charge.amount, &charge.currency)),
            h_amount = escape(&format!("{} {}", shell.t("In"), charge.currency)),
            l_reference = escape(&shell.t("Reference")),
            h_reference = escape(&shell.t("A bank transfer or receipt number; one is made up when empty.")),
            l_record = escape(&shell.t("Record payment")),
            void_heading = escape(&shell.t("Void")),
            l_comment = escape(&shell.t("Why")),
            confirm = escape(&shell.t("Void this charge? It can no longer be paid.")),
            l_void = escape(&shell.t("Void charge")),
        ));
    }
    shell.page_with(
        PageHead::new(Text::dynamic(charge.description.clone())).back(
            t!("Charges"),
            format!("{}/rainmill/pay/charges", admin(ctx)),
        ),
        Markup::raw_unchecked(body),
    )
}

/// The page behind an invoice row.
struct InvoicePages;

impl Screen for InvoicePages {
    fn mount(&self, ctx: &RouteCtx) -> Router {
        let (page_cx, void_cx) = (ctx.clone(), ctx.clone());
        Router::new()
            .route(
                "/{id}",
                get(
                    move |Path(id): Path<i64>, Extension(shell): Extension<Shell>| {
                        let ctx = page_cx.clone();
                        async move { invoice_page(&ctx, id, shell).await }
                    },
                ),
            )
            .route(
                "/{id}/void",
                post(
                    move |Path(id): Path<i64>,
                          Extension(shell): Extension<Shell>,
                          Extension(user): Extension<AuthenticatedUser>,
                          Extension(session): Extension<SessionHandle>,
                          headers: HeaderMap,
                          Form(form): Form<HashMap<String, String>>| {
                        let ctx = void_cx.clone();
                        async move {
                            let comment = form.get("comment").cloned().unwrap_or_default();
                            match invoices::void_invoice(ctx.db(), id, &comment, shell.username())
                                .await
                            {
                                Ok(()) => {
                                    ctx.audit(
                                        &user,
                                        "rainmill.pay.invoice.void",
                                        Some("pay_invoices"),
                                        Some(&id.to_string()),
                                        None,
                                        Some(&comment),
                                    )
                                    .await;
                                    session.push_flash(
                                        FlashLevel::Success,
                                        t!("The invoice was voided."),
                                    );
                                }
                                Err(PayError::Status(status)) => session.push_flash(
                                    FlashLevel::Error,
                                    Text::dynamic(format!(
                                        "The invoice cannot be voided: it is {status}."
                                    )),
                                ),
                                Err(e) => session
                                    .push_flash(FlashLevel::Error, Text::dynamic(e.to_string())),
                            }
                            redirect(
                                format!("{}/rainmill/pay/invoice/{id}", admin(&ctx)),
                                &headers,
                            )
                        }
                    },
                ),
            )
    }
}

async fn invoice_page(ctx: &RouteCtx, id: i64, shell: Shell) -> Response {
    let invoice = match invoices::invoice(ctx.db(), id).await {
        Ok(Some(i)) => i,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return failed(e),
    };
    let (items, log) = match (
        invoices::items(ctx.db(), id).await,
        invoices::invoice_log(ctx.db(), id).await,
    ) {
        (Ok(i), Ok(l)) => (i, l),
        (Err(e), _) | (_, Err(e)) => return failed(e),
    };
    let cur = invoice.currency.clone();
    let show = |minor: i64| escape(&money::display(minor, &cur));
    let charge_link = invoice
        .charge_id
        .map(|c| {
            format!(
                "<a href=\"{}\">{}</a>",
                escape(&format!("{}/rainmill/pay/charge/{c}", admin(ctx))),
                escape(&shell.t("Open the charge"))
            )
        })
        .unwrap_or_default();
    let mut body = card(
        &shell,
        "Invoice",
        &facts(&[
            (shell.t("Status"), escape(invoice.status.as_str())),
            (shell.t("Subtotal"), show(invoice.subtotal)),
            (shell.t("Tax"), show(invoice.tax)),
            (shell.t("Total"), show(invoice.total)),
            (
                shell.t("Customer"),
                escape(&format!(
                    "{} {}",
                    invoice.customer.name, invoice.customer.email
                )),
            ),
            (shell.t("Tax id"), escape(&invoice.customer.tax_id)),
            (shell.t("Created"), escape(&invoice.created_at)),
            (shell.t("Payments"), charge_link),
        ]),
    );
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|l| {
            vec![
                escape(&l.description),
                l.quantity.to_string(),
                show(l.unit_amount),
                show(l.total),
            ]
        })
        .collect();
    body.push_str(&card(
        &shell,
        "Items",
        &table(
            &shell,
            &["Item", "Quantity", "Price", "Total"],
            &rows,
            "No items.",
        ),
    ));
    body.push_str(&card(
        &shell,
        "Status log",
        &table(
            &shell,
            &["When", "Status", "Comment", "By"],
            &log_rows(&log),
            "No changes yet.",
        ),
    ));
    if matches!(invoice.status, InvoiceStatus::Draft | InvoiceStatus::Open) {
        body.push_str(&format!(
            r#"<div class="lat-card lat-card--form"><h3 class="lat-field__heading">{heading}</h3><form method="post" action="{action}" data-lat-widget="form"><input type="hidden" name="_csrf" value="{csrf}"><div class="lat-fields"><div class="lat-field"><label class="lat-field__label" for="pay-void-comment">{l_comment}</label><input class="lat-input" id="pay-void-comment" name="comment"></div></div><div class="lat-actions"><button class="lat-btn lat-btn--danger" type="submit" data-lat-confirm="{confirm}">{l_void}</button></div></form></div>"#,
            heading = escape(&shell.t("Void")),
            action = escape(&format!("{}/rainmill/pay/invoice/{id}/void", admin(ctx))),
            csrf = escape(shell.csrf_token()),
            l_comment = escape(&shell.t("Why")),
            confirm = escape(&shell.t("Void this invoice and its charge? Neither can be paid afterwards.")),
            l_void = escape(&shell.t("Void invoice")),
        ));
    }
    shell.page_with(
        PageHead::new(Text::dynamic(format!(
            "{} {}",
            shell.t("Invoice"),
            invoice.number
        )))
        .back(
            t!("Invoices"),
            format!("{}/rainmill/pay/invoices", admin(ctx)),
        ),
        Markup::raw_unchecked(body),
    )
}
