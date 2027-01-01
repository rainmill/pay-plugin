//! The extension point `rainmill.pay.gateway`: how a plugin that is not
//! built against this one offers a way to pay. The README documents the
//! JSON of each action.

use std::collections::BTreeMap;
use std::sync::Arc;

use laterite_core::extension::{self, Extension, ExtensionCx, ExtensionError, ExtensionReg};
use laterite_core::serde_json::{json, Value};
use laterite_core::strata::async_trait;
use laterite_core::{t, Registry, Text};
use serde::{Deserialize, Serialize};

use crate::store::{Charge, Customer, PayableRef};

/// The point a gateway plugin registers an [`ExtensionReg`] for.
pub const POINT: &str = "rainmill.pay.gateway";

/// The built-in gateway for offline payment: the invoice waits until an
/// administrator records the payment.
pub const MANUAL: &str = "rainmill.pay.manual";

/// The gateways registered at [`POINT`], in the order modules registered them.
#[derive(Clone, Default)]
pub struct Gateways(Arc<Vec<ExtensionReg>>);

impl Gateways {
    /// Those of `registered` that are for [`POINT`].
    pub fn from_registered<'a>(registered: impl IntoIterator<Item = &'a ExtensionReg>) -> Self {
        Self(Arc::new(extension::for_point(registered, POINT)))
    }

    /// The gateways in `registry`.
    pub fn of(registry: &Registry) -> Self {
        Self(Arc::new(extension::of(registry, POINT)))
    }

    /// Whether none is registered.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The gateway `code`.
    pub fn get(&self, code: &str) -> Option<&ExtensionReg> {
        self.0.iter().find(|g| g.code == code)
    }

    /// Every gateway, as its code and the name an administrator reads.
    pub fn list(&self) -> Vec<(String, Text)> {
        self.0
            .iter()
            .map(|g| (g.code.clone(), g.label.clone()))
            .collect()
    }
}

/// A charge as a gateway is given it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChargeSummary {
    /// The public hash.
    pub hash: String,
    /// What is owed, minor units.
    pub amount: i64,
    /// ISO 4217.
    pub currency: String,
    /// What it is for.
    pub description: String,
    /// The lines behind the amount, as the payable gave them; may be empty.
    pub lines: Vec<LineSummary>,
    /// Who pays.
    pub customer: Customer,
    /// The record being paid for.
    pub payable: Option<PayableRef>,
}

/// A line as a gateway is given it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LineSummary {
    /// What is charged for.
    pub description: String,
    /// How many.
    pub quantity: i64,
    /// The price of one, minor units.
    pub unit_amount: i64,
    /// The line's total, minor units.
    pub total: i64,
}

impl ChargeSummary {
    /// The summary of `charge`.
    pub fn of(charge: &Charge) -> Self {
        Self {
            hash: charge.hash.clone(),
            amount: charge.amount,
            currency: charge.currency.clone(),
            description: charge.description.clone(),
            lines: charge
                .lines
                .iter()
                .map(|l| LineSummary {
                    description: l.description.clone(),
                    quantity: l.quantity,
                    unit_amount: l.unit_amount,
                    total: l.total(),
                })
                .collect(),
            customer: Customer {
                tax_id: String::new(),
                ..charge.customer.clone()
            },
            payable: charge.payable.clone(),
        }
    }
}

/// `checkout`'s input.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CheckoutInput {
    /// The charge to pay.
    pub charge: ChargeSummary,
    /// Where the customer comes back to after paying, absolute.
    pub return_url: String,
    /// Where the customer goes when they give up, absolute.
    pub cancel_url: String,
}

/// `checkout`'s answer: a hosted page to send the customer to (`redirect`),
/// or what the theme's script needs to open the provider's own window
/// (`client`). `reference` is the provider's id for the payment, when it
/// has one yet; a client-side checkout always has one.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct CheckoutAnswer {
    /// The hosted page's address.
    pub redirect: Option<String>,
    /// Any JSON the theme's script needs.
    pub client: Option<Value>,
    /// The provider's id for the payment.
    pub reference: Option<String>,
}

/// `webhook`'s input.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct WebhookInput {
    /// The last segment of `/pay/webhooks/{gateway}/{name}`; empty for
    /// `/pay/webhooks/{gateway}`.
    pub name: String,
    /// The request's headers, names in lower case.
    pub headers: BTreeMap<String, String>,
    /// The raw body, as sent.
    pub body: String,
}

/// `confirm`'s input: what the theme's script posted after the provider's
/// window closed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConfirmInput {
    /// The charge being paid.
    pub charge: ChargeSummary,
    /// The reference `checkout` answered, when it answered one.
    pub reference: Option<String>,
    /// The posted fields.
    pub fields: BTreeMap<String, String>,
}

/// `status`'s input.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct StatusInput {
    /// The provider's id for the payment.
    pub reference: String,
    /// The charge's hash.
    pub charge_hash: String,
}

/// `refund`'s input.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RefundInput {
    /// The provider's id for the payment to refund.
    pub reference: String,
    /// How much, minor units.
    pub amount: i64,
    /// ISO 4217.
    pub currency: String,
}

/// The built-in offline gateway: checkout sends the customer back, and the
/// charge waits for an administrator to record the payment.
struct Manual;

#[async_trait]
impl Extension for Manual {
    async fn call(
        &self,
        _cx: &ExtensionCx<'_>,
        action: &str,
        input: Value,
    ) -> Result<Value, ExtensionError> {
        match action {
            "checkout" => Ok(json!({ "redirect": input["return_url"] })),
            _ => Err(ExtensionError::Unsupported),
        }
    }
}

pub(crate) fn register(registry: &mut Registry) {
    registry.add(
        ExtensionReg::new(POINT, MANUAL, t!("Offline payment"), Arc::new(Manual))
            .about(json!({ "offline": true })),
    );
}
