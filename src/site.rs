//! The site's components. `rainmill.pay.charge` gives a page a charge found
//! by its public hash, where the customer stands with it, and the payment
//! methods with their checkout addresses. `rainmill.pay.invoice` gives an
//! invoice, its lines, and its charge's pay state; with no hash it gives the
//! guest lookup form's address.

use laterite_core::serde_json::{json, Value};
use laterite_core::{sqlx, Db};
use laterite_web::theme::component::{
    Component, ComponentContext, ComponentOutput, PropertyDef, PropertyKind,
};
use laterite_web::theme::ThemeError;

use crate::flow::PayState;
use crate::gateway::Gateways;
use crate::invoices;
use crate::money;
use crate::public::PATH;
use crate::store::{self, Charge, PaymentState};

/// A payment method as a page offers it.
#[derive(Debug, Clone)]
pub(crate) struct Offered {
    pub(crate) code: String,
    pub(crate) label: String,
    /// Where its form posts to start paying.
    pub(crate) action: String,
    /// Where a client-side checkout's script posts what the provider answered.
    pub(crate) confirm_action: String,
}

/// A charge as a page shows it.
pub(crate) struct View {
    pub(crate) charge: Charge,
    pub(crate) state: PayState,
    /// Offered only while the charge may be paid.
    pub(crate) methods: Vec<Offered>,
    /// The client-side checkout waiting to be finished, when one is.
    pub(crate) client: Option<Value>,
}

/// The charge `key` as a page shows it; `None` when there is none. Methods
/// whose gateway is not registered are left out when `gateways` is known.
pub(crate) async fn view<'a>(
    db: &Db,
    gateways: &Gateways,
    key: impl Into<store::Key<'a>>,
) -> Result<Option<View>, sqlx::Error> {
    let Some(charge) = store::charge(db, key).await? else {
        return Ok(None);
    };
    let payments = store::payments(db, charge.id).await?;
    let state = PayState::of(&charge, &payments);
    let methods = if state.offers_methods() {
        store::methods(db, true)
            .await?
            .into_iter()
            .filter(|m| gateways.is_empty() || gateways.get(&m.gateway).is_some())
            .map(|m| Offered {
                action: format!("{PATH}/{}/checkout/{}", charge.hash, m.gateway),
                confirm_action: format!("{PATH}/{}/confirm/{}", charge.hash, m.gateway),
                code: m.gateway,
                label: m.label,
            })
            .collect()
    } else {
        Vec::new()
    };
    let client = if state == PayState::Checkout {
        payments
            .iter()
            .rev()
            .find(|p| p.state == PaymentState::Pending && p.client.is_some())
            .map(|p| {
                json!({
                    "gateway": p.gateway,
                    "reference": p.reference,
                    "data": p.client,
                    "confirm_action": format!("{PATH}/{}/confirm/{}", charge.hash, p.gateway),
                })
            })
    } else {
        None
    };
    Ok(Some(View {
        charge,
        state,
        methods,
        client,
    }))
}

/// A charge view as the theme reads it.
fn charge_data(v: &View) -> Value {
    let c = &v.charge;
    let show = |minor: i64| money::display(minor, &c.currency);
    json!({
        "state": v.state,
        "charge": {
            "hash": c.hash,
            "status": c.status,
            "amount": c.amount,
            "amount_display": show(c.amount),
            "tax": c.tax,
            "currency": c.currency,
            "description": c.description,
            "customer": { "name": c.customer.name, "email": c.customer.email, "country": c.customer.country },
            "payable": c.payable,
            "gateway": c.gateway,
            "paid_at": c.paid_at,
            "created_at": c.created_at,
        },
        "lines": c.lines.iter().map(|l| json!({
            "description": l.description,
            "quantity": l.quantity,
            "unit_amount": l.unit_amount,
            "total": l.total(),
            "unit_display": show(l.unit_amount),
            "total_display": show(l.total()),
        })).collect::<Vec<_>>(),
        "methods": v.methods.iter().map(|m| json!({
            "code": m.code,
            "label": m.label,
            "action": m.action,
            "confirm_action": m.confirm_action,
        })).collect::<Vec<_>>(),
        "client": v.client,
    })
}

fn hash_of(cx: &ComponentContext<'_>) -> String {
    cx.properties
        .get("hash")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| cx.params.get("hash").cloned())
        .unwrap_or_default()
}

fn hash_property() -> Vec<PropertyDef> {
    vec![PropertyDef::new(
        "hash",
        "Hash (the page's `hash` parameter when empty)",
        PropertyKind::Text,
    )]
}

fn failed(e: sqlx::Error) -> ThemeError {
    ThemeError::Config(e.to_string())
}

/// The pay part both components render: the state and what it offers.
const PAY_MARKUP: &str = r#"{% if p.state == "paid" %}<p class="pay__state">Paid. Thank you.</p>
{% elif p.state == "submitted" %}<p class="pay__state">Your payment was submitted and is being confirmed.</p>
{% elif p.state == "refunded" %}<p class="pay__state">Refunded.</p>
{% elif p.state == "void" %}<p class="pay__state">This payment was cancelled.</p>
{% else %}{% for m in p.methods %}<form method="post" action="{{ m.action }}"><button type="submit">{{ m.label }}</button></form>{% else %}<p>No payment method is available right now.</p>{% endfor %}{% endif %}"#;

/// The `rainmill.pay.charge` markup when the theme has none of its own.
const CHARGE_MARKUP: &str = r#"{% set p = component %}<section class="pay">
{% if p.state == "missing" %}<p>There is no such payment.</p>
{% else %}<h1>{{ p.charge.description }}</h1>
{% if p.lines %}<table class="pay__lines"><thead><tr><th scope="col">Item</th><th scope="col">Quantity</th><th scope="col">Price</th><th scope="col">Total</th></tr></thead><tbody>{% for l in p.lines %}<tr><td>{{ l.description }}</td><td>{{ l.quantity }}</td><td>{{ l.unit_display }}</td><td>{{ l.total_display }}</td></tr>{% endfor %}</tbody></table>{% endif %}
<p><strong>Total: {{ p.charge.amount_display }}</strong></p>
PAY{% endif %}</section>"#;

/// The `rainmill.pay.invoice` markup when the theme has none of its own.
const INVOICE_MARKUP: &str = r#"{% set d = component %}<section class="pay-invoice">
{% if d.state == "lookup" %}<form class="pay-lookup" method="post" action="{{ d.lookup_action }}"><p><label for="pay-number">Invoice number</label> <input id="pay-number" name="number" required></p><p><label for="pay-email">Email address</label> <input id="pay-email" type="email" name="email" required></p><p><button type="submit">Find</button></p></form>
{% elif d.state == "missing" %}<p>There is no such invoice.</p>
{% else %}<h1>Invoice {{ d.invoice.number }}</h1>
<table class="pay-invoice__lines"><thead><tr><th scope="col">Item</th><th scope="col">Quantity</th><th scope="col">Price</th><th scope="col">Total</th></tr></thead><tbody>{% for l in d.lines %}<tr><td>{{ l.description }}</td><td>{{ l.quantity }}</td><td>{{ l.unit_display }}</td><td>{{ l.total_display }}</td></tr>{% endfor %}</tbody></table>
{% if d.invoice.tax %}<p>Tax: {{ d.invoice.tax_display }}</p>{% endif %}<p><strong>Total: {{ d.invoice.total_display }}</strong></p>
{% if d.invoice.status == "draft" %}<p class="pay__state">This invoice is not ready to be paid yet.</p>{% elif d.pay %}{% set p = d.pay %}PAY{% endif %}
{% endif %}</section>"#;

/// `CHARGE_MARKUP` with the pay part in place.
fn charge_markup() -> &'static str {
    static MARKUP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    MARKUP.get_or_init(|| CHARGE_MARKUP.replace("PAY", PAY_MARKUP))
}

/// `INVOICE_MARKUP` with the pay part in place.
fn invoice_markup() -> &'static str {
    static MARKUP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    MARKUP.get_or_init(|| INVOICE_MARKUP.replace("PAY", PAY_MARKUP))
}

/// The `rainmill.pay.charge` component.
pub(crate) struct ChargeComponent;

#[laterite_core::strata::async_trait]
impl Component for ChargeComponent {
    fn properties(&self) -> Vec<PropertyDef> {
        hash_property()
    }

    fn markup(&self) -> Option<&'static str> {
        Some(charge_markup())
    }

    async fn run(&self, cx: &ComponentContext<'_>) -> Result<ComponentOutput, ThemeError> {
        let hash = hash_of(cx);
        let gateways = crate::installed_gateways();
        match view(cx.db, &gateways, hash.as_str())
            .await
            .map_err(failed)?
        {
            Some(v) => Ok(ComponentOutput::data(charge_data(&v))),
            None => Ok(ComponentOutput::data(json!({ "state": "missing" }))),
        }
    }
}

/// The `rainmill.pay.invoice` component.
pub(crate) struct InvoiceComponent;

#[laterite_core::strata::async_trait]
impl Component for InvoiceComponent {
    fn properties(&self) -> Vec<PropertyDef> {
        hash_property()
    }

    fn markup(&self) -> Option<&'static str> {
        Some(invoice_markup())
    }

    async fn run(&self, cx: &ComponentContext<'_>) -> Result<ComponentOutput, ThemeError> {
        // With the invoices switch off there is no invoice to show.
        if !laterite_admin::switches::is_on(cx.db, crate::INVOICES).await {
            return Ok(ComponentOutput::data(json!({ "state": "missing" })));
        }
        let hash = hash_of(cx);
        let lookup_action = format!("{PATH}/lookup");
        if hash.is_empty() {
            return Ok(ComponentOutput::data(
                json!({ "state": "lookup", "lookup_action": lookup_action }),
            ));
        }
        let Some(i) = invoices::invoice(cx.db, hash.as_str())
            .await
            .map_err(failed)?
        else {
            return Ok(ComponentOutput::data(
                json!({ "state": "missing", "lookup_action": lookup_action }),
            ));
        };
        let items = invoices::items(cx.db, i.id).await.map_err(failed)?;
        let gateways = crate::installed_gateways();
        let pay = match i.charge_id {
            Some(id) => view(cx.db, &gateways, id)
                .await
                .map_err(failed)?
                .map(|v| charge_data(&v)),
            None => None,
        };
        let show = |minor: i64| money::display(minor, &i.currency);
        Ok(ComponentOutput::data(json!({
            "state": pay.as_ref().map(|p| p["state"].clone()).unwrap_or(json!("missing")),
            "invoice": {
                "number": i.number,
                "hash": i.hash,
                "status": i.status,
                "currency": i.currency,
                "subtotal": i.subtotal,
                "tax": i.tax,
                "total": i.total,
                "subtotal_display": show(i.subtotal),
                "tax_display": show(i.tax),
                "total_display": show(i.total),
                "customer": i.customer,
                "related": i.related,
                "due_at": i.due_at,
                "paid_at": i.paid_at,
                "created_at": i.created_at,
            },
            "lines": items.iter().map(|l| json!({
                "description": l.description,
                "quantity": l.quantity,
                "unit_amount": l.unit_amount,
                "total": l.total,
                "unit_display": show(l.unit_amount),
                "total_display": show(l.total),
            })).collect::<Vec<_>>(),
            "pay": pay,
            "lookup_action": lookup_action,
        })))
    }
}
