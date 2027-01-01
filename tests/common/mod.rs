//! What the tests share: the database, a fake card gateway registered at the
//! point as any gateway plugin would, and a recorder for the events.

#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use laterite_core::events::{EventCx, EventError, Listener};
use laterite_core::extension::{Extension, ExtensionCx, ExtensionError, ExtensionReg};
use laterite_core::serde_json::{self, json, Value};
use laterite_core::strata::async_trait;
use laterite_core::{Db, ModuleId, Registry, Text};
use rainmill_pay::{ChargeFailed, ChargePaid, ChargeRefunded, PayModule};

/// The fake gateway's code.
pub const CARD: &str = "acme.card";

/// A fresh database with the admin's and the plugin's tables.
pub async fn db() -> (Db, laterite_core::testing::TestGuard) {
    let mut migrations = laterite_admin::builtin_migrations();
    migrations.push(rainmill_pay::migrations::migrations());
    laterite_core::testing::connect_test(&migrations).await
}

/// What the fake gateway answers `status` with, by reference; `pending`
/// when it has no word yet. Also counts the calls.
#[derive(Default)]
pub struct Provider {
    pub states: Mutex<HashMap<String, String>>,
    pub status_calls: Mutex<usize>,
}

/// A card gateway: a hosted page unless the charge's description says
/// `modal`, webhooks signed with `x-signature: good`, a status, and a
/// confirmation checked by a `signature` field.
pub struct Card(pub Arc<Provider>);

#[async_trait]
impl Extension for Card {
    async fn call(
        &self,
        _cx: &ExtensionCx<'_>,
        action: &str,
        input: Value,
    ) -> Result<Value, ExtensionError> {
        let charge = &input["charge"];
        match action {
            "checkout" => {
                let hash = charge["hash"].as_str().unwrap_or_default();
                let reference = format!("pi_{}", &hash[..8]);
                if charge["description"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("modal")
                {
                    Ok(json!({ "client": { "order": reference }, "reference": reference }))
                } else {
                    Ok(json!({
                        "redirect": format!("https://pay.acme.test/c/{reference}"),
                        "reference": reference,
                    }))
                }
            }
            "webhook" => {
                if input["headers"]["x-signature"] != "good" {
                    return Err(ExtensionError::refused("signature", "bad signature"));
                }
                let body: Value = serde_json::from_str(input["body"].as_str().unwrap_or(""))
                    .map_err(|e| ExtensionError::Shape(e.to_string()))?;
                Ok(body)
            }
            "status" => {
                *self.0.status_calls.lock().unwrap() += 1;
                let reference = input["reference"].as_str().unwrap_or_default();
                let state = self
                    .0
                    .states
                    .lock()
                    .unwrap()
                    .get(reference)
                    .cloned()
                    .unwrap_or_else(|| "pending".into());
                Ok(json!({
                    "reference": reference,
                    "state": state,
                    "amount": 4900,
                    "currency": "EUR",
                }))
            }
            "confirm" => {
                if input["fields"]["signature"] != "ok" {
                    return Err(ExtensionError::refused("signature", "bad signature"));
                }
                Ok(json!({
                    "reference": input["reference"],
                    "state": "succeeded",
                    "amount": charge["amount"],
                    "currency": charge["currency"],
                    "tax": 700,
                }))
            }
            _ => Err(ExtensionError::Unsupported),
        }
    }
}

/// A registry with the plugin and the fake gateway.
pub fn registry(provider: Arc<Provider>) -> Registry {
    let mut registry = Registry::new();
    laterite_admin::manifest::register(&PayModule, &mut registry);
    registry.set_owner(ModuleId::new("acme.gateway"));
    registry.add(ExtensionReg::new(
        rainmill_pay::POINT,
        CARD,
        Text::dynamic("Card"),
        Arc::new(Card(provider)),
    ));
    registry
}

/// Turns the invoices switch off, as Settings > Features does.
pub async fn invoices_off(db: &Db) {
    laterite_admin::settings::set(
        db,
        laterite_admin::switches::CODE,
        &json!({ "rainmill.pay.invoices": false }),
    )
    .await
    .unwrap();
}

/// Every charge event heard, by name and charge id.
#[derive(Clone, Default)]
pub struct Heard(pub Arc<Mutex<Vec<(String, i64)>>>);

impl Heard {
    pub fn names(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|(n, _)| n.clone())
            .collect()
    }
}

#[async_trait]
impl Listener<ChargePaid> for Heard {
    async fn handle(&self, _cx: &EventCx<'_>, e: &ChargePaid) -> Result<(), EventError> {
        self.0
            .lock()
            .unwrap()
            .push(("paid".into(), e.charge.charge_id));
        Ok(())
    }
}

#[async_trait]
impl Listener<ChargeRefunded> for Heard {
    async fn handle(&self, _cx: &EventCx<'_>, e: &ChargeRefunded) -> Result<(), EventError> {
        self.0
            .lock()
            .unwrap()
            .push(("refunded".into(), e.charge.charge_id));
        Ok(())
    }
}

#[async_trait]
impl Listener<ChargeFailed> for Heard {
    async fn handle(&self, _cx: &EventCx<'_>, e: &ChargeFailed) -> Result<(), EventError> {
        self.0
            .lock()
            .unwrap()
            .push(("failed".into(), e.charge.charge_id));
        Ok(())
    }
}

/// An event bus with `heard` listening, and the invoice layer following its
/// charges when `invoices` is on.
pub fn events(db: &Db, heard: &Heard, invoices: bool) -> laterite_core::Events {
    let mut builder = laterite_core::Events::builder(db.clone())
        .listen::<ChargePaid>(heard.clone())
        .listen::<ChargeRefunded>(heard.clone())
        .listen::<ChargeFailed>(heard.clone());
    if invoices {
        builder = builder
            .listen::<ChargePaid>(rainmill_pay::invoices::FollowCharge)
            .listen::<ChargeRefunded>(rainmill_pay::invoices::FollowCharge);
    }
    builder.build().unwrap()
}
