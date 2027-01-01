//! What Pay announces once it is true: a charge paid, refunded or failed.
//! Each carries the payable's type and key, so the plugin that owns the
//! payable reacts: a shop marks its order paid on [`ChargePaid`] and takes
//! it back on [`ChargeRefunded`].

use laterite_core::Event;
use serde::{Deserialize, Serialize};

use crate::store::Charge;

/// What every charge event carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChargeFacts {
    /// The charge's row id.
    pub charge_id: i64,
    /// Its public hash.
    pub hash: String,
    /// What it charged, minor units.
    pub amount: i64,
    /// The tax the gateway reported, minor units.
    pub tax: i64,
    /// ISO 4217.
    pub currency: String,
    /// The payable's type, as its owner named it (`acme.shop.order`); empty
    /// for a charge made with none.
    pub payable_type: String,
    /// The payable's key (`1042`); empty for a charge made with none.
    pub payable_key: String,
    /// The gateway it went through.
    pub gateway: String,
}

impl ChargeFacts {
    fn of(charge: &Charge, gateway: &str) -> Self {
        let (payable_type, payable_key) = charge
            .payable
            .as_ref()
            .map(|p| (p.kind.clone(), p.key.clone()))
            .unwrap_or_default();
        Self {
            charge_id: charge.id,
            hash: charge.hash.clone(),
            amount: charge.amount,
            tax: charge.tax,
            currency: charge.currency.clone(),
            payable_type,
            payable_key,
            gateway: gateway.to_string(),
        }
    }

    /// Whether the charge pays for the record `key` of kind `kind`.
    pub fn is_for(&self, kind: &str, key: &str) -> bool {
        self.payable_type == kind && self.payable_key == key
    }
}

/// A charge was paid in full.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChargePaid {
    /// The charge.
    #[serde(flatten)]
    pub charge: ChargeFacts,
}

impl ChargePaid {
    /// The event for `charge`, paid through `gateway`.
    pub fn of(charge: &Charge, gateway: &str) -> Self {
        Self {
            charge: ChargeFacts::of(charge, gateway),
        }
    }
}

impl Event for ChargePaid {
    const NAME: &'static str = "rainmill.pay.charge.paid";
}

/// Everything paid on a charge was refunded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChargeRefunded {
    /// The charge.
    #[serde(flatten)]
    pub charge: ChargeFacts,
}

impl ChargeRefunded {
    /// The event for `charge`, refunded through `gateway`.
    pub fn of(charge: &Charge, gateway: &str) -> Self {
        Self {
            charge: ChargeFacts::of(charge, gateway),
        }
    }
}

impl Event for ChargeRefunded {
    const NAME: &'static str = "rainmill.pay.charge.refunded";
}

/// A charge's latest payment failed; the charge may be paid again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChargeFailed {
    /// The charge.
    #[serde(flatten)]
    pub charge: ChargeFacts,
    /// The gateway's id for the failed payment.
    pub reference: String,
}

impl ChargeFailed {
    /// The event for `charge`, whose payment `reference` failed with `gateway`.
    pub fn of(charge: &Charge, gateway: &str, reference: &str) -> Self {
        Self {
            charge: ChargeFacts::of(charge, gateway),
            reference: reference.to_string(),
        }
    }
}

impl Event for ChargeFailed {
    const NAME: &'static str = "rainmill.pay.charge.failed";
}
