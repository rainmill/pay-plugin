# Rainmill Pay

Payments for [Laterite](https://laterite.rs) applications. Module id `rainmill.pay`.

```rust
// main.rs
Bootstrap::new("config")
    .modules(plugins_manifest::all()) // rainmill-pay and a gateway plugin under plugins/
    .run()
    .await
```

A **charge** is what gets paid. A **gateway** is a plugin registered at the extension point `rainmill.pay.gateway`; a **payment method** offers a gateway to customers. **Invoices** are an optional layer over charges.

## Charges

```rust
use rainmill_pay::{create_charge, ChargeRequest, Customer, Line};

let charge = create_charge(
    &db,
    &ChargeRequest::for_lines("EUR", "Order 1042", vec![Line::new("Mug", 2, 2450)])
        .customer(Customer::new("Ada", "ada@acme.test").country("DE"))
        .payable("acme.shop.order", "1042")
        .return_url("/orders/1042"),
)
.await?;
// Send the customer to /pay/{charge.hash}, or to the site's payment page.
```

`ChargeRequest` | Sets
--- | ---
`new(amount, currency, description)` | The amount in minor units and an ISO 4217 code.
`for_lines(currency, description, lines)` | The amount as the sum of `lines`.
`.line(line)` | Another line, kept with the charge.
`.customer(customer)` | Name, email, country.
`.payable(type, key)` | The record being paid for.
`.return_url(url)` | Where the customer goes once back from paying; the payment page when unset.

Function | Does
--- | ---
`create_charge(db, &request)` | Makes an open charge; answers its `id` and `hash`.
`charge(db, id_or_hash)` | The charge.
`store::charges_for(db, type, key)` | A payable's charges, newest first.
`store::payments(db, charge_id)` | Its payments and refunds.
`store::charge_log(db, charge_id)` | Its status changes.
`record_payment(db, events, gateway, &report, actor)` | Records a report once; moves the charge and writes its log in one transaction.
`void_charge(db, id, comment, actor)` | Voids a charge not yet paid.

Status | When
--- | ---
`open` | Nothing is with a gateway.
`pending` | A payment is with a gateway.
`paid` | Successful payments cover the amount.
`refunded` | Refunds cover what was paid.
`failed` | The latest attempt failed; still payable.
`void` | Voided.

## Events

```rust
struct MarkOrderPaid;

#[async_trait]
impl Listener<ChargePaid> for MarkOrderPaid {
    async fn handle(&self, cx: &EventCx<'_>, event: &ChargePaid) -> Result<(), EventError> {
        if event.charge.payable_type == "acme.shop.order" {
            acme_shop::mark_paid(cx.db(), &event.charge.payable_key).await?;
        }
        Ok(())
    }
}

registry.listen::<ChargePaid>(MarkOrderPaid);
```

Event | Name | Emitted
--- | --- | ---
`ChargePaid` | `rainmill.pay.charge.paid` | A charge moved to `paid`.
`ChargeRefunded` | `rainmill.pay.charge.refunded` | A charge moved to `refunded`.
`ChargeFailed` | `rainmill.pay.charge.failed` | A charge moved to `failed`; carries `reference`.

Field | Holds
--- | ---
`charge.charge_id` | The charge's id.
`charge.hash` | Its public hash.
`charge.amount`, `charge.tax`, `charge.currency` | Minor units and ISO 4217.
`charge.payable_type`, `charge.payable_key` | The payable; empty for none.
`charge.gateway` | The gateway's code.

## The gateway point

```rust
struct Card;

#[async_trait]
impl Extension for Card {
    async fn call(&self, cx: &ExtensionCx<'_>, action: &str, input: Value) -> Result<Value, ExtensionError> {
        match action {
            "checkout" => Ok(json!({ "redirect": create_session(cx, &input).await?, "reference": "pi_123" })),
            "webhook" => Ok(json!(verify_and_read(cx, &input).await?)),
            "status" => Ok(json!(lookup(cx, &input["reference"]).await?)),
            _ => Err(ExtensionError::Unsupported),
        }
    }
}

registry.add(ExtensionReg::new("rainmill.pay.gateway", "acme.card", t!("Card"), Arc::new(Card)));
```

Action | Input | Answer
--- | --- | ---
`checkout` | `{ charge, return_url, cancel_url }` | `{ "redirect": url, "reference": optional }` or `{ "client": any, "reference": required }`
`confirm` | `{ charge, reference, fields }` | a payment report
`webhook` | `{ name, headers, body }` | a list of payment reports
`status` | `{ reference, charge_hash }` | a payment report
`refund` | `{ reference, amount, currency }` | a payment report

`charge`:

```json
{
  "hash": "9f2c...",
  "amount": 4900,
  "currency": "EUR",
  "description": "Order 1042",
  "lines": [{ "description": "Mug", "quantity": 2, "unit_amount": 2450, "total": 4900 }],
  "customer": { "name": "Ada", "email": "ada@acme.test", "country": "DE", "tax_id": "" },
  "payable": { "type": "acme.shop.order", "key": "1042" }
}
```

A payment report:

```json
{
  "reference": "pi_123",
  "charge_hash": "9f2c...",
  "kind": "payment",
  "state": "succeeded",
  "amount": 4900,
  "currency": "EUR",
  "tax": 0
}
```

Field | Values
--- | ---
`reference` | The provider's id for the payment or refund. Required.
`charge_hash` | Required when the reference is new to Pay.
`kind` | `payment` (default) or `refund`.
`state` | `pending`, `succeeded` or `failed`.
`amount`, `tax` | Minor units; `tax` defaults to `0`.
`currency` | ISO 4217.

`checkout` answer | Pay does
--- | ---
`redirect` | Records a pending payment when `reference` is given, and sends the customer there.
`client` | Records a pending payment with the payload and hands it to the theme: the JSON answer of the checkout route, and `client` on the components.

`webhook` input | Holds
--- | ---
`name` | The last segment of `/pay/webhooks/{gateway}/{name}`; empty for `/pay/webhooks/{gateway}`.
`headers` | The request's headers, names in lower case.
`body` | The raw body.

Error | Means
--- | ---
`ExtensionError::Unsupported` | The gateway has no such action.
`ExtensionError::refused("not_configured", ..)` | Its credentials are not set; checkout says the method is unavailable.
`ExtensionError::refused("signature", ..)` | A webhook that is not the provider's; answered `400`.
`ExtensionError::Unavailable(..)` | The provider cannot be reached; checkout says the method is unavailable, a webhook is answered `503`.

A gateway keeps its own credentials, in the vault plugin or its own settings. The built-in gateway `rainmill.pay.manual` (Offline payment) sends the customer back and leaves the charge open until an administrator records the payment.

## Routes

Route | Does
--- | ---
`GET /pay/{hash}` | The built-in payment page.
`POST /pay/{hash}/checkout/{gateway}` | Starts a checkout; `303` to the provider or the payment page, JSON with `Accept: application/json`.
`POST /pay/{hash}/confirm/{gateway}` | Hands the posted fields to `confirm`; `303` to the payment page, or JSON.
`GET /pay/{hash}/return` | Asks `status` about pending payments, then `303` to the charge's return address or payment page.
`POST /pay/webhooks/{gateway}` | Hands the delivery to `webhook`: `200`, `400` refused, `404` unknown gateway, `503` retry.
`POST /pay/webhooks/{gateway}/{name}` | The same, with `name`.
`POST /pay/lookup` | `number` and `email` of an open invoice, `303` to its page; `422` otherwise; `404` with the invoices switch off.

JSON answer of `checkout`:

```json
{ "redirect": null, "client": { "order": "pi_123" }, "reference": "pi_123", "confirm_action": "/pay/9f2c.../confirm/acme.card" }
```

## Reconcile

The schedule entry `rainmill.pay::reconcile` runs every 10 minutes and asks `status` about pending payments due a check.

Check | After
--- | ---
First | 5 minutes
Second | 30 minutes
Third | 2 hours
Then | every 12 hours

```rust
let gateways = rainmill_pay::installed_gateways();
let cx = rainmill_pay::flow::FlowCx::new(&db, &gateways).events(&events);
rainmill_pay::flow::reconcile(&cx, 200).await?;
```

## Components

```twig
{# pages/pay.htm, url: /checkout/:hash #}
{% component "rainmill.pay.charge" as pay %}
{% if pay.state == "unpaid" %}
  {% for m in pay.methods %}<form method="post" action="{{ m.action }}"><button>{{ m.label }}</button></form>{% endfor %}
{% elif pay.state == "submitted" %}<p>Your payment is being confirmed.</p>
{% elif pay.state == "paid" %}<p>Paid.</p>{% endif %}
```

Component | Property | Gives
--- | --- | ---
`rainmill.pay.charge` | `hash` (the page's `hash` parameter when empty) | `state`, `charge`, `lines`, `methods`, `client`
`rainmill.pay.invoice` | `hash`, the invoice's | `state`, `invoice`, `lines`, `pay` (the charge's data), `lookup_action`

`state` | Offers
--- | ---
`unpaid` | `methods`, each `code`, `label`, `action`, `confirm_action`.
`checkout` | `methods`, and `client`: `gateway`, `reference`, `data`, `confirm_action`.
`submitted` | Nothing: a payment is being confirmed.
`paid`, `refunded`, `void` | Nothing.
`lookup` | `lookup_action` (invoice component with no hash).
`missing` | Nothing; also every invoice with the invoices switch off.

## Invoices

```rust
use rainmill_pay::{create_invoice, Customer, Line, Payable};

let invoice = create_invoice(
    &db,
    &Payable::new("EUR", Customer::new("Ada", "ada@acme.test").tax_id("DE123"))
        .line(Line::new("Consulting", 3, 10_000))
        .tax(5_700)
        .related("acme.crm.project", "7"),
)
.await?;
// invoice.number: INV-000001; pay it at /pay/{invoice.charge_hash}.
```

An invoice owns one charge (payable `rainmill.pay.invoice`, key the invoice id) and moves to `paid` and `refunded` with it. Voiding an invoice voids its charge.

Function | Does
--- | ---
`create_invoice(db, &payable)` | Makes the invoice, its items and its charge; answers `id`, `hash`, `number`, `charge_id`, `charge_hash`.
`invoice(db, id_or_hash)` | The invoice.
`invoices::items(db, id)` | Its lines.
`invoices::invoice_log(db, id)` | Its status changes.
`invoices::lookup(db, number, email)` | The open invoice with that number and email.
`void_invoice(db, id, comment, actor)` | Voids it and its charge.

Invoices sit under the feature switch `rainmill.pay.invoices`, on by default, set in Settings > Features. Off, it hides the Invoices entry, the Invoices screen and an invoice's page (both answer `404`), the invoice component shows `missing`, and the lookup route answers `404`. Charges are taken and paid the same either way, and an invoice that exists still follows its charge.

```rust
if laterite_admin::switches::is_on(&db, rainmill_pay::INVOICES).await {
    let invoice = create_invoice(&db, &payable).await?;
}
```

## Admin

**Payments** holds **Invoices** (with the invoices switch on), **Charges** and **Payment Methods**. A charge's page lists its lines, payments and status log, records an offline payment and voids it. An invoice's page lists its items and status log, links its charge and voids it.

Permission | Allows
--- | ---
`rainmill.pay.charges` | Charges, recording offline payments, voiding charges.
`rainmill.pay.invoices` | Invoices, voiding invoices.
`rainmill.pay.methods` | Payment methods and the Payments settings.

Setting | Holds
--- | ---
Payment page address | A site page with `{hash}` for the charge; `/pay/{hash}` when empty.
Invoice page address | A site page with `{hash}` for the invoice; the payment page when empty.
Invoice number prefix | `INV-` when empty.

## Licence

MIT or Apache-2.0, at your option.
