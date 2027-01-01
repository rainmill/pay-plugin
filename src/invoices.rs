//! Invoices: an optional layer over charges. An invoice numbers what is owed,
//! keeps its lines, and owns one charge (payable `rainmill.pay.invoice`, key
//! the invoice id) that is paid like any other. The invoice follows its
//! charge through [`ChargePaid`] and [`ChargeRefunded`]; nothing about a
//! charge reads these tables.

use laterite_core::events::{EventCx, EventError, Listener};
use laterite_core::query::{bind_values, build, insert_returning_id_on};
use laterite_core::sea_query;
use laterite_core::sqlx;
use laterite_core::strata::async_trait;
use laterite_core::{AnyRowExt, Db};
use sea_query::{Expr, Order, Query};
use serde::{Deserialize, Serialize};

use crate::events::{ChargePaid, ChargeRefunded};
use crate::schema::{PayInvoiceItems, PayInvoices};
use crate::store::{
    self, opt_text, text, ChargeRequest, Customer, Key, Line, LogEntry, PayError, Related,
};

/// The payable type of an invoice's charge.
pub const PAYABLE: &str = "rainmill.pay.invoice";

/// The status log's subject for an invoice.
pub(crate) const INVOICE: &str = "invoice";

/// Where an invoice stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvoiceStatus {
    /// Being prepared.
    Draft,
    /// Awaiting payment.
    Open,
    /// Paid in full.
    Paid,
    /// Refunded.
    Refunded,
    /// Cancelled before it was paid.
    Void,
}

impl InvoiceStatus {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            InvoiceStatus::Draft => "draft",
            InvoiceStatus::Open => "open",
            InvoiceStatus::Paid => "paid",
            InvoiceStatus::Refunded => "refunded",
            InvoiceStatus::Void => "void",
        }
    }

    /// The status a stored name means; `open` for an unknown one.
    pub fn parse(name: &str) -> Self {
        match name {
            "draft" => InvoiceStatus::Draft,
            "paid" => InvoiceStatus::Paid,
            "refunded" => InvoiceStatus::Refunded,
            "void" => InvoiceStatus::Void,
            _ => InvoiceStatus::Open,
        }
    }
}

/// What another plugin hands over to be invoiced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Payable {
    /// Who pays.
    pub customer: Customer,
    /// What is charged, in order.
    pub lines: Vec<Line>,
    /// ISO 4217, such as `EUR`.
    pub currency: String,
    /// Tax on top of the lines, minor units; `0` when the gateway reports it.
    pub tax: i64,
    /// The record invoiced for.
    pub related: Option<Related>,
    /// When payment is due, RFC 3339 UTC.
    pub due_at: Option<String>,
}

impl Payable {
    /// A payable in `currency` for `customer`, with no lines yet.
    pub fn new(currency: impl Into<String>, customer: Customer) -> Self {
        Self {
            customer,
            lines: Vec::new(),
            currency: currency.into(),
            tax: 0,
            related: None,
            due_at: None,
        }
    }

    /// With another line.
    pub fn line(mut self, line: Line) -> Self {
        self.lines.push(line);
        self
    }

    /// With tax on top, minor units.
    pub fn tax(mut self, tax: i64) -> Self {
        self.tax = tax;
        self
    }

    /// Invoicing for the record `id` of kind `kind`.
    pub fn related(mut self, kind: impl Into<String>, id: impl Into<String>) -> Self {
        self.related = Some(Related {
            kind: kind.into(),
            id: id.into(),
        });
        self
    }

    /// Due at `at`, RFC 3339 UTC.
    pub fn due_at(mut self, at: impl Into<String>) -> Self {
        self.due_at = Some(at.into());
        self
    }
}

/// An invoice just made, with its charge.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CreatedInvoice {
    /// Its row id.
    pub id: i64,
    /// Its public hash, for the invoice page.
    pub hash: String,
    /// Its number, such as `INV-000042`.
    pub number: String,
    /// The charge that pays it.
    pub charge_id: i64,
    /// The charge's hash, for the pay routes.
    pub charge_hash: String,
}

/// An invoice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Invoice {
    /// Row id.
    pub id: i64,
    /// Its number.
    pub number: String,
    /// Its public hash.
    pub hash: String,
    /// Where it stands.
    pub status: InvoiceStatus,
    /// ISO 4217.
    pub currency: String,
    /// The lines' sum, minor units.
    pub subtotal: i64,
    /// Tax, minor units.
    pub tax: i64,
    /// What is owed, minor units.
    pub total: i64,
    /// Who pays.
    pub customer: Customer,
    /// The record invoiced for.
    pub related: Option<Related>,
    /// The charge that pays it.
    pub charge_id: Option<i64>,
    /// When payment is due, RFC 3339 UTC.
    pub due_at: Option<String>,
    /// When it was paid, RFC 3339 UTC.
    pub paid_at: Option<String>,
    /// When it was made, RFC 3339 UTC.
    pub created_at: String,
}

/// One line of an invoice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Item {
    /// Row id.
    pub id: i64,
    /// What is charged for.
    pub description: String,
    /// How many.
    pub quantity: i64,
    /// The price of one, minor units.
    pub unit_amount: i64,
    /// The line's total, minor units.
    pub total: i64,
    /// The record the line is about.
    pub related: Option<Related>,
}

const COLUMNS: [PayInvoices; 18] = [
    PayInvoices::Id,
    PayInvoices::Number,
    PayInvoices::Hash,
    PayInvoices::Status,
    PayInvoices::Currency,
    PayInvoices::Subtotal,
    PayInvoices::Tax,
    PayInvoices::Total,
    PayInvoices::CustomerName,
    PayInvoices::CustomerEmail,
    PayInvoices::CustomerCountry,
    PayInvoices::CustomerTaxId,
    PayInvoices::RelatedType,
    PayInvoices::RelatedId,
    PayInvoices::ChargeId,
    PayInvoices::DueAt,
    PayInvoices::PaidAt,
    PayInvoices::CreatedAt,
];

fn related_from(r: &sqlx::any::AnyRow) -> Option<Related> {
    match (opt_text(r, "related_type"), opt_text(r, "related_id")) {
        (Some(kind), Some(id)) => Some(Related { kind, id }),
        _ => None,
    }
}

fn invoice_from(r: &sqlx::any::AnyRow) -> Invoice {
    Invoice {
        id: r.get_int("id").unwrap_or_default(),
        number: text(r, "number"),
        hash: text(r, "hash"),
        status: InvoiceStatus::parse(&text(r, "status")),
        currency: text(r, "currency"),
        subtotal: r.get_int("subtotal").unwrap_or_default(),
        tax: r.get_int("tax").unwrap_or_default(),
        total: r.get_int("total").unwrap_or_default(),
        customer: Customer {
            name: text(r, "customer_name"),
            email: text(r, "customer_email"),
            country: text(r, "customer_country"),
            tax_id: text(r, "customer_tax_id"),
        },
        related: related_from(r),
        charge_id: r.get_int_opt("charge_id").ok().flatten(),
        due_at: opt_text(r, "due_at"),
        paid_at: opt_text(r, "paid_at"),
        created_at: text(r, "created_at"),
    }
}

fn select(key: Key<'_>) -> sea_query::SelectStatement {
    let mut select = Query::select();
    select.columns(COLUMNS).from(PayInvoices::Table);
    match key {
        Key::Id(id) => select.and_where(Expr::col(PayInvoices::Id).eq(id)),
        Key::Hash(hash) => select.and_where(Expr::col(PayInvoices::Hash).eq(hash)),
    };
    select
}

/// Makes an open invoice from `payable`, with its lines and the charge that
/// pays it, in one transaction. The number is the settings' prefix and the
/// id. Refused: no lines, a line with a quantity under 1 or a negative
/// price, negative tax, a currency that is not three letters.
pub async fn create_invoice(db: &Db, payable: &Payable) -> Result<CreatedInvoice, PayError> {
    let currency = store::currency_code(&payable.currency)?;
    if payable.lines.is_empty() {
        return Err(PayError::Invalid(
            "a payable needs at least one line".into(),
        ));
    }
    if payable
        .lines
        .iter()
        .any(|l| l.quantity < 1 || l.unit_amount < 0)
    {
        return Err(PayError::Invalid(
            "a line's quantity is at least 1 and its price is not negative".into(),
        ));
    }
    if payable.tax < 0 {
        return Err(PayError::Invalid("tax is not negative".into()));
    }
    let subtotal: i64 = payable.lines.iter().map(Line::total).sum();
    let total = subtotal + payable.tax;
    let settings = crate::settings::PaySettings::load(db).await;
    let hash = store::random_hash();
    let at = store::now();
    let c = &payable.customer;
    let (related_type, related_id) = match &payable.related {
        Some(r) => (Some(r.kind.clone()), Some(r.id.clone())),
        None => (None, None),
    };

    let mut tx = db.pool.begin().await?;
    let insert = Query::insert()
        .into_table(PayInvoices::Table)
        .columns([
            PayInvoices::Number,
            PayInvoices::Hash,
            PayInvoices::Status,
            PayInvoices::Currency,
            PayInvoices::Subtotal,
            PayInvoices::Tax,
            PayInvoices::Total,
            PayInvoices::CustomerName,
            PayInvoices::CustomerEmail,
            PayInvoices::CustomerCountry,
            PayInvoices::CustomerTaxId,
            PayInvoices::RelatedType,
            PayInvoices::RelatedId,
            PayInvoices::DueAt,
            PayInvoices::CreatedAt,
            PayInvoices::UpdatedAt,
        ])
        .values_panic([
            // The number needs the id; the hash holds its place, unique too.
            hash.clone().into(),
            hash.clone().into(),
            InvoiceStatus::Open.as_str().into(),
            currency.clone().into(),
            subtotal.into(),
            payable.tax.into(),
            total.into(),
            c.name.trim().to_string().into(),
            c.email.trim().to_string().into(),
            c.country.trim().to_ascii_uppercase().into(),
            c.tax_id.trim().to_string().into(),
            related_type.into(),
            related_id.into(),
            payable.due_at.clone().into(),
            at.clone().into(),
            at.clone().into(),
        ])
        .to_owned();
    let id = insert_returning_id_on(db.backend, &mut tx, insert, PayInvoices::Id).await?;
    let number = format!("{}{id:06}", settings.number_prefix());
    for (order, line) in payable.lines.iter().enumerate() {
        let (related_type, related_id) = match &line.related {
            Some(r) => (Some(r.kind.clone()), Some(r.id.clone())),
            None => (None, None),
        };
        let (sql, values) = build(
            db.backend,
            Query::insert()
                .into_table(PayInvoiceItems::Table)
                .columns([
                    PayInvoiceItems::InvoiceId,
                    PayInvoiceItems::Description,
                    PayInvoiceItems::Quantity,
                    PayInvoiceItems::UnitAmount,
                    PayInvoiceItems::Total,
                    PayInvoiceItems::RelatedType,
                    PayInvoiceItems::RelatedId,
                    PayInvoiceItems::SortOrder,
                ])
                .values_panic([
                    id.into(),
                    line.description.clone().into(),
                    line.quantity.into(),
                    line.unit_amount.into(),
                    line.total().into(),
                    related_type.into(),
                    related_id.into(),
                    (order as i32).into(),
                ])
                .to_owned(),
        );
        bind_values(sqlx::query(&sql), values)
            .execute(&mut *tx)
            .await?;
    }
    let mut request = ChargeRequest::new(total, currency, format!("Invoice {number}"))
        .customer(payable.customer.clone())
        .payable(PAYABLE, id.to_string());
    request.lines = payable.lines.clone();
    if let Some(page) = settings.invoice_url(&hash) {
        request = request.return_url(page);
    }
    let charge = store::create_charge_on(&mut tx, db, &request).await?;
    let (sql, values) = build(
        db.backend,
        Query::update()
            .table(PayInvoices::Table)
            .value(PayInvoices::Number, number.clone())
            .value(PayInvoices::ChargeId, charge.id)
            .and_where(Expr::col(PayInvoices::Id).eq(id))
            .to_owned(),
    );
    bind_values(sqlx::query(&sql), values)
        .execute(&mut *tx)
        .await?;
    store::log_on(
        &mut tx,
        db,
        INVOICE,
        id,
        InvoiceStatus::Open.as_str(),
        "Created",
        "system",
    )
    .await?;
    tx.commit().await?;
    Ok(CreatedInvoice {
        id,
        hash,
        number,
        charge_id: charge.id,
        charge_hash: charge.hash,
    })
}

/// The invoice with this id or hash.
pub async fn invoice<'a>(db: &Db, key: impl Into<Key<'a>>) -> Result<Option<Invoice>, sqlx::Error> {
    let key = key.into();
    if matches!(key, Key::Hash(h) if h.trim().is_empty()) {
        return Ok(None);
    }
    let (sql, values) = build(db.backend, select(key));
    let row = bind_values(sqlx::query(&sql), values)
        .fetch_optional(&db.pool)
        .await?;
    Ok(row.as_ref().map(invoice_from))
}

/// The open invoice numbered `number` for `email` (compared without case),
/// for a guest looking theirs up. `None` when either does not match.
pub async fn lookup(db: &Db, number: &str, email: &str) -> Result<Option<Invoice>, sqlx::Error> {
    let (number, email) = (number.trim(), email.trim());
    if number.is_empty() || email.is_empty() {
        return Ok(None);
    }
    let (sql, values) = build(
        db.backend,
        Query::select()
            .columns(COLUMNS)
            .from(PayInvoices::Table)
            .and_where(Expr::col(PayInvoices::Number).eq(number))
            .to_owned(),
    );
    let row = bind_values(sqlx::query(&sql), values)
        .fetch_optional(&db.pool)
        .await?;
    Ok(row.as_ref().map(invoice_from).filter(|i| {
        i.status == InvoiceStatus::Open && i.customer.email.eq_ignore_ascii_case(email)
    }))
}

/// An invoice's lines, in order.
pub async fn items(db: &Db, invoice_id: i64) -> Result<Vec<Item>, sqlx::Error> {
    let (sql, values) = build(
        db.backend,
        Query::select()
            .columns([
                PayInvoiceItems::Id,
                PayInvoiceItems::Description,
                PayInvoiceItems::Quantity,
                PayInvoiceItems::UnitAmount,
                PayInvoiceItems::Total,
                PayInvoiceItems::RelatedType,
                PayInvoiceItems::RelatedId,
            ])
            .from(PayInvoiceItems::Table)
            .and_where(Expr::col(PayInvoiceItems::InvoiceId).eq(invoice_id))
            .order_by(PayInvoiceItems::SortOrder, Order::Asc)
            .order_by(PayInvoiceItems::Id, Order::Asc)
            .to_owned(),
    );
    let rows = bind_values(sqlx::query(&sql), values)
        .fetch_all(&db.pool)
        .await?;
    Ok(rows
        .iter()
        .map(|r| Item {
            id: r.get_int("id").unwrap_or_default(),
            description: text(r, "description"),
            quantity: r.get_int("quantity").unwrap_or_default(),
            unit_amount: r.get_int("unit_amount").unwrap_or_default(),
            total: r.get_int("total").unwrap_or_default(),
            related: related_from(r),
        })
        .collect())
}

/// An invoice's status changes, oldest first.
pub async fn invoice_log(db: &Db, invoice_id: i64) -> Result<Vec<LogEntry>, sqlx::Error> {
    store::log_of(db, INVOICE, invoice_id).await
}

/// Voids an invoice that is a draft or open, and its charge, logging
/// `comment` as `actor`, in one transaction.
pub async fn void_invoice(db: &Db, id: i64, comment: &str, actor: &str) -> Result<(), PayError> {
    let mut tx = db.pool.begin().await?;
    let (sql, values) = build(db.backend, select(Key::Id(id)));
    let invoice = bind_values(sqlx::query(&sql), values)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(invoice_from)
        .ok_or(PayError::NotFound)?;
    if !matches!(invoice.status, InvoiceStatus::Draft | InvoiceStatus::Open) {
        return Err(PayError::Status(invoice.status.as_str()));
    }
    if let Some(charge_id) = invoice.charge_id {
        store::void_charge_on(&mut tx, db, charge_id, comment, actor).await?;
    }
    let (sql, values) = build(
        db.backend,
        Query::update()
            .table(PayInvoices::Table)
            .value(PayInvoices::Status, InvoiceStatus::Void.as_str())
            .value(PayInvoices::UpdatedAt, store::now())
            .and_where(Expr::col(PayInvoices::Id).eq(id))
            .to_owned(),
    );
    bind_values(sqlx::query(&sql), values)
        .execute(&mut *tx)
        .await?;
    let comment = match comment.trim() {
        "" => "Voided",
        words => words,
    };
    store::log_on(
        &mut tx,
        db,
        INVOICE,
        id,
        InvoiceStatus::Void.as_str(),
        comment,
        actor,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Moves invoice `id` to `to` from one of `from`, with its log row; a tax
/// the gateway reported is kept when the invoice had none. Does nothing for
/// an invoice in any other status.
async fn follow(
    db: &Db,
    id: i64,
    from: &[InvoiceStatus],
    to: InvoiceStatus,
    tax: i64,
    comment: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = db.pool.begin().await?;
    let (sql, values) = build(db.backend, select(Key::Id(id)));
    let Some(invoice) = bind_values(sqlx::query(&sql), values)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(invoice_from)
    else {
        return Ok(());
    };
    if !from.contains(&invoice.status) {
        return Ok(());
    }
    let at = store::now();
    let (sql, values) = {
        let mut update = Query::update();
        update
            .table(PayInvoices::Table)
            .value(PayInvoices::Status, to.as_str())
            .value(PayInvoices::UpdatedAt, at.clone())
            .and_where(Expr::col(PayInvoices::Id).eq(id));
        if to == InvoiceStatus::Paid {
            update.value(PayInvoices::PaidAt, at);
            if invoice.tax == 0 && tax > 0 {
                update.value(PayInvoices::Tax, tax);
            }
        }
        build(db.backend, update)
    };
    bind_values(sqlx::query(&sql), values)
        .execute(&mut *tx)
        .await?;
    store::log_on(&mut tx, db, INVOICE, id, to.as_str(), comment, "system").await?;
    tx.commit().await
}

/// Moves an invoice with its charge: paid when the charge is paid, refunded
/// when it is refunded. The module registers it when invoices are on.
pub struct FollowCharge;

fn invoice_id(payable_type: &str, payable_key: &str) -> Option<i64> {
    (payable_type == PAYABLE)
        .then(|| payable_key.parse().ok())
        .flatten()
}

#[async_trait]
impl Listener<ChargePaid> for FollowCharge {
    async fn handle(&self, cx: &EventCx<'_>, event: &ChargePaid) -> Result<(), EventError> {
        let c = &event.charge;
        let Some(id) = invoice_id(&c.payable_type, &c.payable_key) else {
            return Ok(());
        };
        follow(
            cx.db(),
            id,
            &[InvoiceStatus::Draft, InvoiceStatus::Open],
            InvoiceStatus::Paid,
            c.tax,
            &format!("Paid through {}", c.gateway),
        )
        .await
        .map_err(EventError::from)
    }
}

#[async_trait]
impl Listener<ChargeRefunded> for FollowCharge {
    async fn handle(&self, cx: &EventCx<'_>, event: &ChargeRefunded) -> Result<(), EventError> {
        let c = &event.charge;
        let Some(id) = invoice_id(&c.payable_type, &c.payable_key) else {
            return Ok(());
        };
        follow(
            cx.db(),
            id,
            &[InvoiceStatus::Paid],
            InvoiceStatus::Refunded,
            0,
            &format!("Refunded through {}", c.gateway),
        )
        .await
        .map_err(EventError::from)
    }
}
