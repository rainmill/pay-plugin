//! Rainmill Pay: payments for a Laterite application.
//!
//! A **charge** is what gets paid: an amount in a currency, for a payable
//! another plugin names by type and key. A customer pays it by its public
//! hash through a **gateway**, a plugin registered at the extension point
//! `rainmill.pay.gateway`; a payment method offers a gateway to customers.
//! What the gateway reports through its webhook, its status or a
//! client-side confirmation settles the payment, and a reconcile job asks
//! about payments still pending. The owner of the payable hears
//! [`ChargePaid`], [`ChargeRefunded`] and [`ChargeFailed`].
//!
//! **Invoices** are an optional layer: an invoice numbers what is owed,
//! keeps its lines and owns one charge, and follows it when it is paid or
//! refunded. `[plugins.rainmill.pay] invoices = false` leaves them out.
//!
//! ```ignore
//! let charge = rainmill_pay::create_charge(
//!     &db,
//!     &ChargeRequest::new(4900, "EUR", "Order 1042")
//!         .customer(Customer::new("Ada", "ada@acme.test"))
//!         .payable("acme.shop.order", "1042"),
//! )
//! .await?;
//! // Send the customer to /pay/{charge.hash}.
//! ```
#![warn(missing_docs)]

pub mod admin;
pub mod events;
pub mod flow;
pub mod gateway;
pub mod invoices;
pub mod migrations;
pub mod money;
pub mod public;
mod schema;
pub mod settings;
mod site;
pub mod store;

use std::sync::{Arc, OnceLock};

use laterite_core::module::BootCx;
use laterite_core::schedule::{ScheduleEntry, ScheduleRegistry};
use laterite_core::strata::async_trait;
use laterite_core::{CoreResult, MigrationSet, Module, ModuleId, Registry};
use laterite_web::theme::component::ComponentReg;

pub use events::{ChargeFacts, ChargeFailed, ChargePaid, ChargeRefunded};
pub use gateway::{Gateways, MANUAL, POINT};
pub use invoices::{create_invoice, invoice, void_invoice, Invoice, InvoiceStatus, Payable};
pub use store::{
    charge, create_charge, record_payment, void_charge, Charge, ChargeRequest, ChargeStatus,
    Customer, Line, PayError, PaymentKind, PaymentReport, PaymentState,
};

/// The module's id.
pub const MODULE_ID: &str = "rainmill.pay";

/// The gateways the running application registered, once it booted.
static INSTALLED: OnceLock<Gateways> = OnceLock::new();

/// The gateways the running application registered; none before it booted.
pub fn installed_gateways() -> Gateways {
    INSTALLED.get().cloned().unwrap_or_default()
}

/// Keeps `gateways` as the running application's, when none are kept yet.
pub(crate) fn install_gateways(gateways: Gateways) {
    let _ = INSTALLED.set(gateways);
}

/// This plugin's entry point, collected by the generated plugins manifest.
/// Invoices are on unless the configuration turns them off.
pub fn module() -> Box<dyn Module> {
    Box::new(PayModule::new(settings::PayConfig::load().invoices))
}

/// The Rainmill Pay plugin.
pub struct PayModule {
    invoices: bool,
}

impl PayModule {
    /// The plugin, with the invoice layer on or off.
    pub fn new(invoices: bool) -> Self {
        Self { invoices }
    }
}

impl Default for PayModule {
    fn default() -> Self {
        Self::new(true)
    }
}

/// What `plugin.yaml` declares: the id, the name and what the plugin needs.
fn manifest() -> &'static laterite_core::manifest::Manifest {
    laterite_core::manifest!()
}

#[async_trait]
impl Module for PayModule {
    fn id(&self) -> ModuleId {
        manifest().id()
    }

    fn manifest(&self) -> Option<&'static laterite_core::manifest::Manifest> {
        Some(manifest())
    }

    fn migrations(&self) -> MigrationSet {
        migrations::migrations()
    }

    fn register(&self, registry: &mut Registry) {
        gateway::register(registry);
        public::register(registry, self.invoices);
        admin::register(registry, self.invoices);
        registry.add(ComponentReg::new(
            "rainmill.pay.charge",
            "Payment",
            Arc::new(site::ChargeComponent),
        ));
        if self.invoices {
            registry.add(ComponentReg::new(
                "rainmill.pay.invoice",
                "Invoice",
                Arc::new(site::InvoiceComponent),
            ));
            registry.listen::<ChargePaid>(invoices::FollowCharge);
            registry.listen::<ChargeRefunded>(invoices::FollowCharge);
        }
        registry.add_schedule(
            ScheduleEntry::new(flow::RECONCILE, "*/10 * * * *")
                .description("Asks payment gateways about payments still pending.")
                .run(|cx| async move {
                    let gateways = installed_gateways();
                    let flow = flow::FlowCx::new(cx.db(), &gateways)
                        .events(cx.events())
                        .queue(cx.queue());
                    flow::reconcile(&flow, flow::RECONCILE_BATCH)
                        .await
                        .map(|_| ())
                        .map_err(|e| laterite_core::CoreError::Internal(e.to_string()))
                }),
        );
    }

    async fn boot(&self, cx: &BootCx<'_>) -> CoreResult<()> {
        install_gateways(Gateways::of(cx.registry));
        Ok(())
    }
}
