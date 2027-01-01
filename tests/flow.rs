//! Charges, payments and invoices through the public Rust API and the flow:
//! a charge paid with invoices off, recording that is idempotent, the status
//! log and events, a failure and a refund, the offline gateway, a
//! client-side checkout confirmed, the reconcile job backing off, and an
//! invoice paid through its charge.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use common::{Heard, Provider, CARD};
use laterite_core::query::{bind_values, build};
use laterite_core::sea_query::{Alias, Expr, Query};
use laterite_core::serde_json::json;
use laterite_core::sqlx;
use laterite_web::theme::component::ComponentReg;
use rainmill_pay::flow::{self, FlowCx, FlowError, PayState};
use rainmill_pay::store::{self, charge_log};
use rainmill_pay::{
    create_charge, invoices, record_payment, ChargeRequest, ChargeStatus, Customer, Gateways,
    InvoiceStatus, Line, PayError, Payable, PaymentReport, PaymentState, MANUAL,
};

fn order() -> ChargeRequest {
    ChargeRequest::for_lines(
        "eur",
        "Order 1042",
        vec![Line::new("Mug", 2, 1500), Line::new("Poster", 1, 1900)],
    )
    .customer(Customer::new("Ada", "ada@acme.test").country("de"))
    .payable("acme.shop.order", "1042")
}

/// Moves every pending payment's next check into the past.
async fn make_due(db: &laterite_core::Db) {
    let (sql, values) = build(
        db.backend,
        Query::update()
            .table(Alias::new("pay_payments"))
            .value(Alias::new("next_check_at"), "2000-01-01T00:00:00Z")
            .and_where(Expr::col(Alias::new("state")).eq("pending"))
            .to_owned(),
    );
    bind_values(sqlx::query(&sql), values)
        .execute(&db.pool)
        .await
        .unwrap();
}

fn statuses(log: &[store::LogEntry]) -> Vec<&str> {
    log.iter().map(|e| e.status.as_str()).collect()
}

#[tokio::test]
async fn a_charge_is_paid_through_a_gateway_with_invoices_off() {
    let (db, _guard) = common::db().await;
    let provider = Arc::new(Provider::default());
    let registry = common::registry(provider.clone());
    common::invoices_off(&db).await;
    // The invoice layer sits under its switch: the resource names it.
    assert!(
        registry
            .items::<laterite_admin::Resource>()
            .iter()
            .any(|r| r.base_path == "/invoices"
                && r.switch.as_deref() == Some(rainmill_pay::INVOICES))
    );
    assert!(!laterite_admin::switches::is_on(&db, rainmill_pay::INVOICES).await);
    let gateways = Gateways::of(&registry);
    let heard = Heard::default();
    let events = common::events(&db, &heard, false);
    let cx = FlowCx::new(&db, &gateways).events(&events);

    let created = create_charge(&db, &order()).await.unwrap();
    let charge = store::charge(&db, created.id).await.unwrap().unwrap();
    assert_eq!(
        (charge.amount, charge.currency.as_str()),
        (4900, "EUR"),
        "the sum of the lines"
    );
    assert_eq!(charge.status, ChargeStatus::Open);
    assert_eq!(charge.payable.as_ref().unwrap().key, "1042");

    // A gateway that is not an enabled payment method is refused.
    let refused = flow::checkout(
        &cx,
        &created.hash,
        CARD,
        "https://acme.test/r",
        "https://acme.test/c",
    )
    .await;
    assert!(matches!(refused, Err(FlowError::UnknownGateway(_))));
    store::save_method(&db, CARD, "Card", true, 0)
        .await
        .unwrap();

    let started = flow::checkout(
        &cx,
        &created.hash,
        CARD,
        "https://acme.test/r",
        "https://acme.test/c",
    )
    .await
    .unwrap();
    let reference = started.reference.clone().unwrap();
    assert!(started.redirect.unwrap().ends_with(&reference));
    let charge = store::charge(&db, created.id).await.unwrap().unwrap();
    assert_eq!(charge.status, ChargeStatus::Pending);
    let payments = store::payments(&db, charge.id).await.unwrap();
    assert_eq!(PayState::of(&charge, &payments), PayState::Submitted);
    // A payment being confirmed is never started twice.
    let again = flow::checkout(&cx, &created.hash, CARD, "r", "c").await;
    assert!(matches!(again, Err(FlowError::Submitted)));

    let report = json!([{
        "reference": reference,
        "charge_hash": created.hash,
        "state": "succeeded",
        "amount": 4900,
        "currency": "EUR",
    }])
    .to_string();
    let mut bad = BTreeMap::new();
    bad.insert("x-signature".to_string(), "forged".to_string());
    let forged = flow::webhook(&cx, CARD, "", bad, report.clone()).await;
    assert!(matches!(
        forged,
        Err(FlowError::Gateway(
            laterite_core::extension::ExtensionError::Refused { .. }
        ))
    ));
    assert_eq!(
        store::charge(&db, created.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        ChargeStatus::Pending,
        "a refused webhook changes nothing"
    );

    let mut good = BTreeMap::new();
    good.insert("x-signature".to_string(), "good".to_string());
    let recorded = flow::webhook(&cx, CARD, "", good.clone(), report.clone())
        .await
        .unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].status, ChargeStatus::Paid);
    // The same delivery again is recorded once.
    let again = flow::webhook(&cx, CARD, "", good, report).await.unwrap();
    assert!(!again[0].changed);
    assert_eq!(store::payments(&db, created.id).await.unwrap().len(), 1);
    assert_eq!(heard.names(), ["paid"], "one event for one payment");

    let charge = store::charge(&db, created.id).await.unwrap().unwrap();
    assert_eq!(charge.status, ChargeStatus::Paid);
    assert!(charge.paid_at.is_some());
    assert_eq!(charge.gateway.as_deref(), Some(CARD));
    let log = charge_log(&db, created.id).await.unwrap();
    assert_eq!(statuses(&log), ["open", "pending", "paid"]);
    assert_eq!(log[2].actor, format!("gateway:{CARD}"));
}

#[tokio::test]
async fn a_failed_payment_leaves_the_charge_payable_and_a_refund_closes_it() {
    let (db, _guard) = common::db().await;
    let heard = Heard::default();
    let events = common::events(&db, &heard, false);
    let created = create_charge(&db, &order()).await.unwrap();
    let report = |reference: &str, state| {
        PaymentReport::new(reference, state, 4900, "EUR").charge(created.hash.clone())
    };

    let failed = record_payment(
        &db,
        Some(&events),
        CARD,
        &report("pi_1", PaymentState::Failed),
        "t",
    )
    .await
    .unwrap();
    assert_eq!(failed.status, ChargeStatus::Failed);
    assert!(failed.status.payable());
    // A settled payment never moves back.
    let late = record_payment(
        &db,
        Some(&events),
        CARD,
        &report("pi_1", PaymentState::Pending),
        "t",
    )
    .await
    .unwrap();
    assert!(!late.changed);

    let paid = record_payment(
        &db,
        Some(&events),
        CARD,
        &report("pi_2", PaymentState::Succeeded),
        "t",
    )
    .await
    .unwrap();
    assert_eq!(paid.status, ChargeStatus::Paid);
    let refund = report("re_1", PaymentState::Succeeded).refund();
    let refunded = record_payment(&db, Some(&events), CARD, &refund, "t")
        .await
        .unwrap();
    assert_eq!(refunded.status, ChargeStatus::Refunded);
    assert_eq!(heard.names(), ["failed", "paid", "refunded"]);
    let log = charge_log(&db, created.id).await.unwrap();
    assert_eq!(statuses(&log), ["open", "failed", "paid", "refunded"]);

    // A voided charge takes no payment; a paid one cannot be voided.
    let other = create_charge(&db, &order()).await.unwrap();
    store::void_charge(&db, other.id, "Cancelled order", "ada")
        .await
        .unwrap();
    assert_eq!(
        store::charge(&db, other.id).await.unwrap().unwrap().status,
        ChargeStatus::Void
    );
    assert!(matches!(
        store::void_charge(&db, created.id, "", "ada").await,
        Err(PayError::Status("refunded"))
    ));
}

#[tokio::test]
async fn a_charge_request_is_checked() {
    let (db, _guard) = common::db().await;
    let bad_currency = ChargeRequest::new(100, "euro", "x");
    assert!(matches!(
        create_charge(&db, &bad_currency).await,
        Err(PayError::Invalid(_))
    ));
    let negative = ChargeRequest::new(-1, "EUR", "x");
    assert!(matches!(
        create_charge(&db, &negative).await,
        Err(PayError::Invalid(_))
    ));
    let unknown = PaymentReport::new("pi_x", PaymentState::Succeeded, 1, "EUR").charge("nope");
    assert!(matches!(
        record_payment(&db, None, CARD, &unknown, "t").await,
        Err(PayError::NotFound)
    ));
}

#[tokio::test]
async fn the_offline_gateway_waits_for_a_recorded_payment() {
    let (db, _guard) = common::db().await;
    let registry = common::registry(Arc::new(Provider::default()));
    let gateways = Gateways::of(&registry);
    let cx = FlowCx::new(&db, &gateways);
    store::save_method(&db, MANUAL, "Bank transfer", true, 0)
        .await
        .unwrap();
    let created = create_charge(&db, &order()).await.unwrap();

    let started = flow::checkout(&cx, &created.hash, MANUAL, "https://acme.test/back", "c")
        .await
        .unwrap();
    assert_eq!(started.redirect.as_deref(), Some("https://acme.test/back"));
    assert!(started.reference.is_none());
    let charge = store::charge(&db, created.id).await.unwrap().unwrap();
    assert_eq!(charge.status, ChargeStatus::Open, "nothing is paid yet");
    assert_eq!(charge.gateway.as_deref(), Some(MANUAL));

    let received = PaymentReport::new("TRX-778", PaymentState::Succeeded, 4900, "EUR")
        .charge(created.hash.clone());
    let recorded = record_payment(&db, None, MANUAL, &received, "ada")
        .await
        .unwrap();
    assert_eq!(recorded.status, ChargeStatus::Paid);
    let log = charge_log(&db, created.id).await.unwrap();
    assert_eq!(log.last().unwrap().actor, "ada");
}

#[tokio::test]
async fn a_client_side_checkout_is_confirmed_by_the_gateway() {
    let (db, _guard) = common::db().await;
    let registry = common::registry(Arc::new(Provider::default()));
    let gateways = Gateways::of(&registry);
    let cx = FlowCx::new(&db, &gateways);
    store::save_method(&db, CARD, "Card", true, 0)
        .await
        .unwrap();
    let created = create_charge(&db, &ChargeRequest::new(4900, "EUR", "Pay in a modal"))
        .await
        .unwrap();

    let started = flow::checkout(&cx, &created.hash, CARD, "r", "c")
        .await
        .unwrap();
    assert!(started.redirect.is_none());
    let reference = started.reference.unwrap();
    assert_eq!(started.client.unwrap()["order"], reference.as_str());
    let charge = store::charge(&db, created.id).await.unwrap().unwrap();
    let payments = store::payments(&db, created.id).await.unwrap();
    assert_eq!(
        PayState::of(&charge, &payments),
        PayState::Checkout,
        "the methods stay offered while the modal is open"
    );
    assert_eq!(
        payments[0].client.as_ref().unwrap()["order"],
        reference.as_str()
    );

    let mut forged = BTreeMap::new();
    forged.insert("signature".to_string(), "no".to_string());
    assert!(flow::confirm(&cx, &created.hash, CARD, forged)
        .await
        .is_err());
    let mut fields = BTreeMap::new();
    fields.insert("signature".to_string(), "ok".to_string());
    let recorded = flow::confirm(&cx, &created.hash, CARD, fields)
        .await
        .unwrap();
    assert_eq!(recorded.status, ChargeStatus::Paid);
    let charge = store::charge(&db, created.id).await.unwrap().unwrap();
    assert_eq!(charge.tax, 700, "the tax the gateway reported is kept");
    let payments = store::payments(&db, created.id).await.unwrap();
    assert_eq!(
        payments.len(),
        1,
        "the confirmation settles the same payment"
    );
    assert!(payments[0].client.is_none());
}

#[tokio::test]
async fn the_reconcile_job_asks_about_pending_payments_less_and_less_often() {
    let (db, _guard) = common::db().await;
    let provider = Arc::new(Provider::default());
    let registry = common::registry(provider.clone());
    let gateways = Gateways::of(&registry);
    let heard = Heard::default();
    let events = common::events(&db, &heard, false);
    let cx = FlowCx::new(&db, &gateways).events(&events);
    store::save_method(&db, CARD, "Card", true, 0)
        .await
        .unwrap();
    let created = create_charge(&db, &order()).await.unwrap();
    let reference = flow::checkout(&cx, &created.hash, CARD, "r", "c")
        .await
        .unwrap()
        .reference
        .unwrap();

    assert_eq!(
        flow::reconcile(&cx, 10).await.unwrap(),
        0,
        "nothing is due in its first five minutes"
    );
    make_due(&db).await;
    assert_eq!(flow::reconcile(&cx, 10).await.unwrap(), 1);
    let payment = store::payment(&db, CARD, &reference)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(payment.state, PaymentState::Pending);
    assert_eq!(payment.checks, 1);
    assert!(payment.checked_at.is_some());
    assert_eq!(
        flow::reconcile(&cx, 10).await.unwrap(),
        0,
        "the next check waits thirty minutes"
    );

    provider
        .states
        .lock()
        .unwrap()
        .insert(reference.clone(), "succeeded".into());
    make_due(&db).await;
    assert_eq!(flow::reconcile(&cx, 10).await.unwrap(), 1);
    assert_eq!(*provider.status_calls.lock().unwrap(), 2);
    assert_eq!(
        store::charge(&db, created.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        ChargeStatus::Paid
    );
    assert_eq!(heard.names(), ["paid"]);
    make_due(&db).await;
    assert_eq!(
        flow::reconcile(&cx, 10).await.unwrap(),
        0,
        "a settled payment is not asked about"
    );
}

#[tokio::test]
async fn an_invoice_is_paid_through_its_charge() {
    let (db, _guard) = common::db().await;
    let provider = Arc::new(Provider::default());
    let registry = common::registry(provider.clone());
    assert!(registry
        .items::<ComponentReg>()
        .iter()
        .any(|c| c.code == "rainmill.pay.invoice"));
    let gateways = Gateways::of(&registry);
    let heard = Heard::default();
    let events = common::events(&db, &heard, true);
    let cx = FlowCx::new(&db, &gateways).events(&events);
    store::save_method(&db, CARD, "Card", true, 0)
        .await
        .unwrap();

    let payable = Payable::new("EUR", Customer::new("Ada", "Ada@Acme.test").tax_id("DE123"))
        .line(Line::new("Consulting", 3, 10_000))
        .tax(5_700)
        .related("acme.crm.project", "7");
    let created = invoices::create_invoice(&db, &payable).await.unwrap();
    assert_eq!(created.number, format!("INV-{:06}", created.id));
    let invoice = invoices::invoice(&db, created.id).await.unwrap().unwrap();
    assert_eq!(
        (invoice.subtotal, invoice.tax, invoice.total),
        (30_000, 5_700, 35_700)
    );
    assert_eq!(invoice.status, InvoiceStatus::Open);
    let charge = store::charge(&db, created.charge_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(charge.amount, 35_700);
    let payable_ref = charge.payable.unwrap();
    assert_eq!(payable_ref.kind, invoices::PAYABLE);
    assert_eq!(payable_ref.key, created.id.to_string());
    assert_eq!(invoices::items(&db, created.id).await.unwrap().len(), 1);

    // A guest finds it by number and email, in any case; never by another email.
    let found = invoices::lookup(&db, &created.number, "ada@acme.TEST")
        .await
        .unwrap();
    assert_eq!(found.unwrap().id, created.id);
    assert!(invoices::lookup(&db, &created.number, "eve@acme.test")
        .await
        .unwrap()
        .is_none());

    let reference = flow::checkout(&cx, &created.charge_hash, CARD, "r", "c")
        .await
        .unwrap()
        .reference
        .unwrap();
    let report = json!([{
        "reference": reference,
        "charge_hash": created.charge_hash,
        "state": "succeeded",
        "amount": 35_700,
        "currency": "EUR",
    }])
    .to_string();
    let mut headers = BTreeMap::new();
    headers.insert("x-signature".to_string(), "good".to_string());
    flow::webhook(&cx, CARD, "", headers, report).await.unwrap();

    let invoice = invoices::invoice(&db, created.id).await.unwrap().unwrap();
    assert_eq!(invoice.status, InvoiceStatus::Paid);
    assert!(invoice.paid_at.is_some());
    let log = invoices::invoice_log(&db, created.id).await.unwrap();
    assert_eq!(statuses(&log), ["open", "paid"]);
    // A paid invoice is not found by the guest lookup any more.
    assert!(invoices::lookup(&db, &created.number, "ada@acme.test")
        .await
        .unwrap()
        .is_none());

    // Voiding an invoice voids its charge.
    let other = invoices::create_invoice(&db, &payable).await.unwrap();
    invoices::void_invoice(&db, other.id, "Sent twice", "ada")
        .await
        .unwrap();
    assert_eq!(
        store::charge(&db, other.charge_id)
            .await
            .unwrap()
            .unwrap()
            .status,
        ChargeStatus::Void
    );
    assert!(matches!(
        invoices::void_invoice(&db, created.id, "", "ada").await,
        Err(PayError::Status("paid"))
    ));
}
