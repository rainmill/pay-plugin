//! The pay flow, apart from HTTP: checkout, a client-side confirmation, a
//! gateway's webhook, asking about pending payments, and the reconcile job.
//! All of it works on charges.
//!
//! A payment is settled only by what a gateway reports through `webhook`,
//! `status` or `confirm`; a customer coming back from the provider's page
//! settles nothing by itself.

use std::collections::BTreeMap;

use laterite_core::extension::{ExtensionCx, ExtensionError, ExtensionReg};
use laterite_core::serde_json::Value;
use laterite_core::{Db, Events, Queue};
use serde::Serialize;

use crate::gateway::{
    ChargeSummary, CheckoutAnswer, CheckoutInput, ConfirmInput, Gateways, StatusInput, WebhookInput,
};
use crate::store::{
    self, Charge, ChargeStatus, PayError, Payment, PaymentKind, PaymentReport, PaymentState,
    Recorded,
};

/// What the flow works with.
#[derive(Clone, Copy)]
#[non_exhaustive]
pub struct FlowCx<'a> {
    /// The database.
    pub db: &'a Db,
    /// The event bus, for [`crate::events`].
    pub events: Option<&'a Events>,
    /// The queue, handed on to gateways.
    pub queue: Option<&'a Queue>,
    /// The gateways registered.
    pub gateways: &'a Gateways,
}

impl<'a> FlowCx<'a> {
    /// A context over `db` and `gateways`.
    pub fn new(db: &'a Db, gateways: &'a Gateways) -> Self {
        Self {
            db,
            events: None,
            queue: None,
            gateways,
        }
    }

    /// With the event bus.
    pub fn events(mut self, events: &'a Events) -> Self {
        self.events = Some(events);
        self
    }

    /// With the queue.
    pub fn queue(mut self, queue: &'a Queue) -> Self {
        self.queue = Some(queue);
        self
    }

    fn extension_cx(&self) -> ExtensionCx<'a> {
        let mut cx = ExtensionCx::new(self.db);
        if let Some(events) = self.events {
            cx = cx.events(events);
        }
        if let Some(queue) = self.queue {
            cx = cx.queue(queue);
        }
        cx
    }
}

/// Why the flow stopped.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FlowError {
    /// No charge has that hash.
    #[error("no such charge")]
    NotFound,
    /// The charge cannot be paid: it is paid, refunded or void.
    #[error("the charge is {}", .0.as_str())]
    NotPayable(ChargeStatus),
    /// A payment is already with a gateway, waiting to be confirmed.
    #[error("a payment is already being confirmed")]
    Submitted,
    /// No such gateway is registered, or it is not an enabled payment method.
    #[error("no payment method `{0}`")]
    UnknownGateway(String),
    /// The gateway did not answer as the point documents.
    #[error(transparent)]
    Gateway(#[from] ExtensionError),
    /// Pay refused the gateway's report.
    #[error(transparent)]
    Pay(#[from] PayError),
    /// The database refused.
    #[error(transparent)]
    Db(#[from] laterite_core::sqlx::Error),
}

/// Where a customer stands with a charge, for a page to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PayState {
    /// Payable and nothing is with a gateway: the payment methods are
    /// offered. A failed attempt leaves a charge here.
    Unpaid,
    /// A client-side checkout was started: the theme's script finishes it,
    /// and the payment methods are still offered.
    Checkout,
    /// A payment is with a gateway, waiting to be confirmed: nothing is
    /// offered, so it cannot be paid twice.
    Submitted,
    /// Paid.
    Paid,
    /// Refunded.
    Refunded,
    /// Void.
    Void,
}

impl PayState {
    /// The state of `charge` with its `payments`.
    pub fn of(charge: &Charge, payments: &[Payment]) -> Self {
        match charge.status {
            ChargeStatus::Paid => PayState::Paid,
            ChargeStatus::Refunded => PayState::Refunded,
            ChargeStatus::Void => PayState::Void,
            ChargeStatus::Open | ChargeStatus::Pending | ChargeStatus::Failed => {
                let pending = payments
                    .iter()
                    .filter(|p| p.state == PaymentState::Pending && p.kind == PaymentKind::Payment);
                let (mut client, mut submitted) = (false, false);
                for p in pending {
                    if p.client.is_some() {
                        client = true;
                    } else {
                        submitted = true;
                    }
                }
                if submitted {
                    PayState::Submitted
                } else if client {
                    PayState::Checkout
                } else {
                    PayState::Unpaid
                }
            }
        }
    }

    /// Whether the payment methods are offered in this state.
    pub fn offers_methods(self) -> bool {
        matches!(self, PayState::Unpaid | PayState::Checkout)
    }
}

/// What a checkout started.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Started {
    /// Where to send the customer, for a hosted page.
    pub redirect: Option<String>,
    /// What the theme's script needs, for a client-side checkout.
    pub client: Option<Value>,
    /// The provider's id for the payment.
    pub reference: Option<String>,
}

fn actor(gateway: &str) -> String {
    format!("gateway:{gateway}")
}

async fn charge_and_payments(
    cx: &FlowCx<'_>,
    hash: &str,
) -> Result<(Charge, Vec<Payment>), FlowError> {
    let charge = store::charge(cx.db, hash)
        .await?
        .ok_or(FlowError::NotFound)?;
    let payments = store::payments(cx.db, charge.id).await?;
    Ok((charge, payments))
}

/// The gateway `code`, when it is registered and an enabled payment method.
async fn enabled<'g>(cx: &FlowCx<'g>, code: &str) -> Result<&'g ExtensionReg, FlowError> {
    let method = store::methods(cx.db, true)
        .await?
        .into_iter()
        .any(|m| m.gateway == code);
    match cx.gateways.get(code) {
        Some(gateway) if method => Ok(gateway),
        _ => Err(FlowError::UnknownGateway(code.to_string())),
    }
}

/// Starts paying the charge `hash` through `gateway`, handing it
/// `return_url` and `cancel_url`. A reference in the answer is recorded as a
/// pending payment, with the client payload when there is one.
pub async fn checkout(
    cx: &FlowCx<'_>,
    hash: &str,
    gateway: &str,
    return_url: &str,
    cancel_url: &str,
) -> Result<Started, FlowError> {
    let (charge, payments) = charge_and_payments(cx, hash).await?;
    if !charge.status.payable() {
        return Err(FlowError::NotPayable(charge.status));
    }
    if PayState::of(&charge, &payments) == PayState::Submitted {
        return Err(FlowError::Submitted);
    }
    let reg = enabled(cx, gateway).await?;
    let input = CheckoutInput {
        charge: ChargeSummary::of(&charge),
        return_url: return_url.to_string(),
        cancel_url: cancel_url.to_string(),
    };
    let answer: CheckoutAnswer = reg.call_as(&cx.extension_cx(), "checkout", &input).await?;
    let redirect = answer.redirect.filter(|r| !r.trim().is_empty());
    if redirect.is_none() && answer.client.is_none() {
        return Err(ExtensionError::Shape(
            "checkout answered neither `redirect` nor `client`".into(),
        )
        .into());
    }
    let reference = answer.reference.filter(|r| !r.trim().is_empty());
    if answer.client.is_some() && reference.is_none() {
        return Err(ExtensionError::Shape("a `client` checkout needs a `reference`".into()).into());
    }
    if let Some(reference) = &reference {
        let report = PaymentReport::new(
            reference.clone(),
            PaymentState::Pending,
            charge.amount,
            charge.currency.clone(),
        )
        .charge(charge.hash.clone());
        let recorded =
            store::record_payment(cx.db, cx.events, gateway, &report, &actor(gateway)).await?;
        if let Some(client) = &answer.client {
            store::set_client(cx.db, recorded.payment_id, client).await?;
        }
    }
    store::set_gateway(cx.db, charge.id, gateway).await?;
    Ok(Started {
        redirect,
        client: answer.client,
        reference,
    })
}

/// Hands what the theme's script posted after a client-side checkout to
/// `gateway`'s `confirm`, and records the report it answers.
pub async fn confirm(
    cx: &FlowCx<'_>,
    hash: &str,
    gateway: &str,
    fields: BTreeMap<String, String>,
) -> Result<Recorded, FlowError> {
    let (charge, payments) = charge_and_payments(cx, hash).await?;
    let reg = cx
        .gateways
        .get(gateway)
        .ok_or_else(|| FlowError::UnknownGateway(gateway.to_string()))?;
    let reference = payments
        .iter()
        .rev()
        .find(|p| p.gateway == gateway && p.state == PaymentState::Pending)
        .map(|p| p.reference.clone());
    let input = ConfirmInput {
        charge: ChargeSummary::of(&charge),
        reference,
        fields,
    };
    let mut report: PaymentReport = reg.call_as(&cx.extension_cx(), "confirm", &input).await?;
    if report.charge_hash.is_none() {
        report.charge_hash = Some(charge.hash.clone());
    }
    Ok(store::record_payment(cx.db, cx.events, gateway, &report, &actor(gateway)).await?)
}

/// Hands a delivery to `gateway`'s `webhook` and records every report it
/// answers. A report for a charge Pay does not hold is passed over.
pub async fn webhook(
    cx: &FlowCx<'_>,
    gateway: &str,
    name: &str,
    headers: BTreeMap<String, String>,
    body: String,
) -> Result<Vec<Recorded>, FlowError> {
    let reg = cx
        .gateways
        .get(gateway)
        .ok_or_else(|| FlowError::UnknownGateway(gateway.to_string()))?;
    let input = WebhookInput {
        name: name.to_string(),
        headers,
        body,
    };
    let reports: Vec<PaymentReport> = reg.call_as(&cx.extension_cx(), "webhook", &input).await?;
    let mut recorded = Vec::with_capacity(reports.len());
    for report in &reports {
        match store::record_payment(cx.db, cx.events, gateway, report, &actor(gateway)).await {
            Ok(r) => recorded.push(r),
            Err(PayError::NotFound) => tracing::warn!(
                gateway,
                reference = %report.reference,
                "a webhook reported a payment for a charge this application does not hold"
            ),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(recorded)
}

/// Asks `payment`'s gateway for its `status` and records the answer.
async fn ask(cx: &FlowCx<'_>, payment: &Payment, hash: &str) -> Result<Recorded, FlowError> {
    let reg = cx
        .gateways
        .get(&payment.gateway)
        .ok_or_else(|| FlowError::UnknownGateway(payment.gateway.clone()))?;
    let input = StatusInput {
        reference: payment.reference.clone(),
        charge_hash: hash.to_string(),
    };
    let mut report: PaymentReport = reg.call_as(&cx.extension_cx(), "status", &input).await?;
    if report.reference.is_empty() {
        report.reference = payment.reference.clone();
    }
    if report.charge_hash.is_none() {
        report.charge_hash = Some(hash.to_string());
    }
    Ok(store::record_payment(
        cx.db,
        cx.events,
        &payment.gateway,
        &report,
        &actor(&payment.gateway),
    )
    .await?)
}

/// Asks the gateways about the charge `hash`'s pending payments, as a
/// customer comes back from paying, and records what they answer. Answers
/// the charge as it stands afterwards. A gateway that cannot say is left
/// for the webhook and the reconcile job.
pub async fn check_pending(cx: &FlowCx<'_>, hash: &str) -> Result<Charge, FlowError> {
    let (charge, payments) = charge_and_payments(cx, hash).await?;
    for payment in payments.iter().filter(|p| p.state == PaymentState::Pending) {
        if let Err(e) = ask(cx, payment, &charge.hash).await {
            tracing::info!(gateway = %payment.gateway, reference = %payment.reference, error = %e, "a pending payment's status could not be read");
        }
    }
    store::charge(cx.db, charge.id)
        .await?
        .ok_or(FlowError::NotFound)
}

/// The reconcile job: asks each gateway about the pending payments due a
/// check (five minutes after they started, then after 30 minutes, 2 hours,
/// and every 12 hours), records the answers and notes each check. Answers
/// how many it asked about.
pub async fn reconcile(cx: &FlowCx<'_>, limit: u64) -> Result<usize, FlowError> {
    let due = store::due_checks(cx.db, &store::now(), limit).await?;
    for payment in &due {
        let hash = store::charge(cx.db, payment.charge_id)
            .await?
            .map(|c| c.hash)
            .unwrap_or_default();
        if let Err(e) = ask(cx, payment, &hash).await {
            tracing::info!(gateway = %payment.gateway, reference = %payment.reference, error = %e, "the reconcile job could not read a pending payment's status");
        }
        store::mark_checked(cx.db, payment.id, payment.checks).await?;
    }
    Ok(due.len())
}

/// The reconcile schedule entry's name.
pub const RECONCILE: &str = "rainmill.pay::reconcile";

/// At most this many payments are asked about in one run.
pub const RECONCILE_BATCH: u64 = 200;
