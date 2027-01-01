//! The public routes and the admin through the real router: checkout, the
//! return, the built-in payment page, a client-side confirmation, the
//! webhooks (plain and named, a refused signature, an unknown gateway), the
//! guest lookup, and the admin's charges, invoices and payment methods.

mod common;

use std::sync::Arc;

use common::{Provider, CARD};
use laterite_admin::axum::body::Body;
use laterite_admin::axum::http::{Request, StatusCode};
use laterite_admin::axum::Router;
use laterite_admin::{router, AdminConfig, Contributions};
use laterite_auth::{AuthConfig, AuthService, NewOperator, RequestContext};
use laterite_core::serde_json::json;
use laterite_core::{CatalogStore, Db};
use rainmill_pay::{
    create_charge, invoices, store, ChargeRequest, ChargeStatus, Customer, InvoiceStatus, Line,
    Payable,
};
use tower::ServiceExt;

const BASE: &str = "/rainmill/pay";

/// The admin and the public routes, with the invoices switch on or off.
async fn app(db: &Db, invoices: bool) -> Router {
    use laterite_admin::routes::{PublicRouteReg, ScreenReg};
    use laterite_admin::{Permission, Resource};
    if !invoices {
        common::invoices_off(db).await;
    }
    let mut registry = common::registry(Arc::new(Provider::default()));
    let mut resources = registry.take::<Resource>();
    for r in &mut resources {
        r.base_path = format!("{BASE}{}", r.base_path);
        if let Some(form) = r.form.as_mut() {
            form.base_path = r.base_path.clone();
        }
    }
    let mut screens = registry.take::<ScreenReg>();
    for s in &mut screens {
        s.base_path = format!("{BASE}{}", s.base_path);
    }
    let permissions = registry.take::<Permission>();
    let option_sources = registry.take::<laterite_admin::options::OptionSourceReg>();
    let column_types = registry.take::<laterite_admin::list::ColumnTypeReg>();
    let public_routes = registry.take::<PublicRouteReg>();
    let nav = registry.take::<laterite_admin::nav::NavItem>();
    let settings = registry.take::<laterite_admin::settings::SettingsItem>();
    let switches = registry.take::<laterite_admin::switches::SwitchReg>();
    let mut config = AdminConfig::default();
    config.storage_dir = std::env::temp_dir()
        .join(format!("rainmill-pay-{}", std::process::id()))
        .to_string_lossy()
        .to_string();
    router(
        AuthService::new(db.clone(), AuthConfig::default()),
        db.clone(),
        Contributions {
            resources,
            screens,
            permissions,
            option_sources,
            column_types,
            public_routes,
            nav,
            settings,
            switches,
            plugin_defined: Arc::new(registry),
            ..Default::default()
        },
        config,
        Arc::new(CatalogStore::default()),
    )
}

async fn superuser(db: &Db) -> String {
    let svc = AuthService::new(db.clone(), AuthConfig::default());
    svc.create_superuser(NewOperator {
        username: "root",
        email: "root@acme.test",
        first_name: "Root",
        last_name: None,
        password: "secretpw12345",
        timezone: None,
    })
    .await
    .unwrap();
    let token = svc
        .authenticate("root", "secretpw12345", &RequestContext::default())
        .await
        .unwrap()
        .token;
    svc.set_session_data(&token, r#"{"v":1,"csrf":"tok-123"}"#)
        .await
        .unwrap();
    token
}

async fn send(app: &Router, req: Request<Body>) -> (StatusCode, Option<String>, String) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = laterite_admin::axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        location,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

fn visit(path: &str) -> Request<Body> {
    Request::builder().uri(path).body(Body::empty()).unwrap()
}

/// A form posted from the site itself.
fn submit(path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header("sec-fetch-site", "same-origin")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// A provider's delivery: from another site, signed or not.
fn deliver(path: &str, signature: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header("sec-fetch-site", "cross-site")
        .header("x-signature", signature)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn admin_get(path: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(path)
        .header("cookie", format!("laterite_session={token}"))
        .body(Body::empty())
        .unwrap()
}

fn admin_post(path: &str, token: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header("cookie", format!("laterite_session={token}"))
        .header("sec-fetch-site", "same-origin")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-csrf-token", "tok-123")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn order() -> ChargeRequest {
    ChargeRequest::for_lines("EUR", "Order 1042", vec![Line::new("Mug", 2, 2450)])
        .customer(Customer::new("Ada", "ada@acme.test"))
        .payable("acme.shop.order", "1042")
}

#[tokio::test]
async fn a_customer_pays_a_charge_and_the_webhook_settles_it() {
    let (db, _guard) = common::db().await;
    let app = app(&db, false).await;
    store::save_method(&db, CARD, "Card", true, 0)
        .await
        .unwrap();
    let created = create_charge(&db, &order()).await.unwrap();
    let hash = &created.hash;

    let (status, _, page) = send(&app, visit(&format!("/pay/{hash}"))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains(&format!("/pay/{hash}/checkout/{CARD}")),
        "{page}"
    );

    let (status, location, _) =
        send(&app, submit(&format!("/pay/{hash}/checkout/{CARD}"), "")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let location = location.unwrap();
    assert!(
        location.starts_with("https://pay.acme.test/c/pi_"),
        "{location}"
    );
    let reference = location.rsplit('/').next().unwrap().to_string();

    // Back from the provider: nothing is settled by the return alone.
    let (status, location, _) = send(&app, visit(&format!("/pay/{hash}/return"))).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some(format!("/pay/{hash}").as_str()));
    let (_, _, page) = send(&app, visit(&format!("/pay/{hash}"))).await;
    assert!(page.contains("being confirmed"), "{page}");
    assert!(
        !page.contains("/checkout/"),
        "a submitted payment offers nothing to pay twice"
    );
    let (status, location, _) =
        send(&app, submit(&format!("/pay/{hash}/checkout/{CARD}"), "")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some(format!("/pay/{hash}").as_str()));

    let report = json!([{
        "reference": reference,
        "charge_hash": hash,
        "state": "succeeded",
        "amount": 4900,
        "currency": "EUR",
    }])
    .to_string();
    let webhook = format!("/pay/webhooks/{CARD}");
    let (status, _, _) = send(&app, deliver(&webhook, "forged", &report)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = send(&app, deliver("/pay/webhooks/acme.nobody", "good", &report)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(
        &app,
        deliver(&format!("{webhook}/payments"), "good", &report),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a named webhook reaches the gateway too"
    );
    let (status, _, _) = send(&app, deliver(&webhook, "good", &report)).await;
    assert_eq!(status, StatusCode::OK);

    let charge = store::charge(&db, created.id).await.unwrap().unwrap();
    assert_eq!(charge.status, ChargeStatus::Paid);
    assert_eq!(store::payments(&db, created.id).await.unwrap().len(), 1);
    let (_, _, page) = send(&app, visit(&format!("/pay/{hash}"))).await;
    assert!(page.contains("Paid. Thank you."), "{page}");
}

#[tokio::test]
async fn a_client_side_checkout_answers_json_and_is_confirmed() {
    let (db, _guard) = common::db().await;
    let app = app(&db, false).await;
    store::save_method(&db, CARD, "Card", true, 0)
        .await
        .unwrap();
    let created = create_charge(&db, &ChargeRequest::new(4900, "EUR", "Pay in a modal"))
        .await
        .unwrap();
    let hash = &created.hash;
    let request = Request::builder()
        .method("POST")
        .uri(format!("/pay/{hash}/checkout/{CARD}"))
        .header("sec-fetch-site", "same-origin")
        .header("accept", "application/json")
        .body(Body::empty())
        .unwrap();
    let (status, _, body) = send(&app, request).await;
    assert_eq!(status, StatusCode::OK);
    let answer: laterite_core::serde_json::Value =
        laterite_core::serde_json::from_str(&body).unwrap();
    assert!(answer["client"]["order"].is_string());
    assert_eq!(
        answer["confirm_action"],
        format!("/pay/{hash}/confirm/{CARD}")
    );

    let (status, location, _) = send(
        &app,
        submit(&format!("/pay/{hash}/confirm/{CARD}"), "signature=ok"),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some(format!("/pay/{hash}").as_str()));
    let charge = store::charge(&db, created.id).await.unwrap().unwrap();
    assert_eq!(charge.status, ChargeStatus::Paid);
}

#[tokio::test]
async fn a_guest_finds_an_invoice_by_number_and_email() {
    let (db, _guard) = common::db().await;
    let app = app(&db, true).await;
    let payable = Payable::new("EUR", Customer::new("Ada", "ada@acme.test")).line(Line::new(
        "Consulting",
        1,
        10_000,
    ));
    let created = invoices::create_invoice(&db, &payable).await.unwrap();

    let body = format!("number={}&email=ADA%40acme.test", created.number);
    let (status, location, _) = send(&app, submit("/pay/lookup", &body)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location.as_deref(),
        Some(format!("/pay/{}", created.charge_hash).as_str())
    );

    let wrong_email = format!("number={}&email=eve%40acme.test", created.number);
    let (status, _, first) = send(&app, submit("/pay/lookup", &wrong_email)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, _, second) = send(
        &app,
        submit("/pay/lookup", "number=INV-999999&email=eve%40acme.test"),
    )
    .await;
    assert!(first.contains("No unpaid invoice has that number and email address."));
    assert_eq!(
        first.replace(&created.number, "INV-999999"),
        second,
        "a wrong email reads the same as a number nobody has"
    );

    // With the invoices switch off there is no lookup.
    common::invoices_off(&db).await;
    let (status, _, _) = send(&app, submit("/pay/lookup", &body)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_admin_shows_charges_records_an_offline_payment_and_voids_an_invoice() {
    let (db, _guard) = common::db().await;
    let app = app(&db, true).await;
    let root = superuser(&db).await;

    for page in ["charges", "methods", "methods/new", "invoices"] {
        let (status, _, body) = send(&app, admin_get(&format!("/admin{BASE}/{page}"), &root)).await;
        assert_eq!(status, StatusCode::OK, "{page}: {body}");
    }
    let (_, _, form) = send(&app, admin_get(&format!("/admin{BASE}/methods/new"), &root)).await;
    assert!(
        form.contains(CARD) && form.contains(rainmill_pay::MANUAL),
        "the registered gateways are offered"
    );

    let created = create_charge(&db, &order()).await.unwrap();
    let (status, _, body) = send(
        &app,
        admin_get(&format!("/admin{BASE}/charge/{}", created.id), &root),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("Record an offline payment"));
    let (status, _, _) = send(
        &app,
        admin_post(
            &format!("/admin{BASE}/charge/{}/payment", created.id),
            &root,
            "amount=49.00&reference=TRX-1",
        ),
    )
    .await;
    assert!(status.is_redirection(), "{status}");
    let charge = store::charge(&db, created.id).await.unwrap().unwrap();
    assert_eq!(charge.status, ChargeStatus::Paid);
    assert_eq!(charge.gateway.as_deref(), Some(rainmill_pay::MANUAL));

    let payable = Payable::new("EUR", Customer::new("Ada", "ada@acme.test")).line(Line::new(
        "Consulting",
        1,
        10_000,
    ));
    let invoice = invoices::create_invoice(&db, &payable).await.unwrap();
    let (status, _, body) = send(
        &app,
        admin_get(&format!("/admin{BASE}/invoice/{}", invoice.id), &root),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(&invoice.number));
    let (status, _, _) = send(
        &app,
        admin_post(
            &format!("/admin{BASE}/invoice/{}/void", invoice.id),
            &root,
            "comment=Sent+twice",
        ),
    )
    .await;
    assert!(status.is_redirection(), "{status}");
    let voided = invoices::invoice(&db, invoice.id).await.unwrap().unwrap();
    assert_eq!(voided.status, InvoiceStatus::Void);
}

#[tokio::test]
async fn with_the_invoices_switch_off_the_admin_has_no_invoice_screens() {
    let (db, _guard) = common::db().await;
    let app = app(&db, false).await;
    let root = superuser(&db).await;
    let (status, _, body) = send(&app, admin_get(&format!("/admin{BASE}/charges"), &root)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.contains(&format!("href=\"/admin{BASE}/invoices\"")),
        "no Invoices entry: {body}"
    );
    let (status, _, _) = send(&app, admin_get(&format!("/admin{BASE}/invoices"), &root)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(&app, admin_get(&format!("/admin{BASE}/invoice/1"), &root)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Charges are taken and paid the same.
    let created = create_charge(&db, &order()).await.unwrap();
    let (status, _, _) = send(
        &app,
        admin_get(&format!("/admin{BASE}/charge/{}", created.id), &root),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}
