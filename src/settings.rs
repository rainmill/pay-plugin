//! The plugin's settings (Settings > Payments): where the site shows a
//! charge and an invoice, and the invoice number prefix; and its section of
//! the application's configuration, which turns invoices on or off.

use laterite_admin::settings::SettingsModel;
use laterite_core::Db;
use serde::{Deserialize, Serialize};

use crate::store::Charge;

/// The storage key, which `plugin.yaml` names under `settings`.
pub const CODE: &str = "rainmill.pay.settings";

/// The stored settings; every field has a default.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PaySettings {
    /// The site page where a charge is paid, `{hash}` standing for its hash;
    /// the built-in page under `/pay` when empty.
    pub payment_page: String,
    /// Put before the invoice id in its number; `INV-` when empty.
    pub number_prefix: String,
    /// The site page showing an invoice, `{hash}` standing for the invoice's
    /// hash; the charge's payment page when empty.
    pub invoice_page: String,
}

impl SettingsModel for PaySettings {
    const CODE: &'static str = CODE;
}

impl PaySettings {
    /// The saved settings, or the defaults when none were saved.
    pub async fn load(db: &Db) -> Self {
        laterite_admin::settings::store::load::<Self>(db)
            .await
            .unwrap_or_default()
    }

    /// The number prefix, `INV-` when none is set.
    pub fn number_prefix(&self) -> String {
        match self.number_prefix.trim() {
            "" => "INV-".to_string(),
            prefix => prefix.to_string(),
        }
    }

    /// Where a customer pays the charge with `hash`.
    pub fn payment_url(&self, hash: &str) -> String {
        match self.payment_page.trim() {
            "" => format!("{}/{hash}", crate::public::PATH),
            page => page.replace("{hash}", hash),
        }
    }

    /// Where a customer goes once back from paying `charge`: its own return
    /// address, else its payment page.
    pub fn after_payment(&self, charge: &Charge) -> String {
        charge
            .return_url
            .clone()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| self.payment_url(&charge.hash))
    }

    /// Where a customer sees the invoice with `hash`, when the site has an
    /// invoice page.
    pub fn invoice_url(&self, hash: &str) -> Option<String> {
        match self.invoice_page.trim() {
            "" => None,
            page => Some(page.replace("{hash}", hash)),
        }
    }
}

/// `[plugins.rainmill.pay]` in the application's configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PayConfig {
    /// Whether the invoice layer is on: the Invoices screen, the invoice
    /// component, the guest lookup and invoices following their charges.
    /// `true` unless set.
    pub invoices: bool,
}

impl Default for PayConfig {
    fn default() -> Self {
        Self { invoices: true }
    }
}

impl PayConfig {
    /// The application's section, or the defaults when it cannot be read.
    pub fn load() -> Self {
        laterite_core::config::plugin::<Self>(crate::MODULE_ID).unwrap_or_else(|e| {
            tracing::error!(error = %e, "[plugins.rainmill.pay] could not be read; using the defaults");
            Self::default()
        })
    }
}
