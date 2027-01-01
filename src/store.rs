//! Charges and their payments: making a charge, reading one, recording what
//! a gateway reports, and voiding. A charge is the unit that gets paid; it
//! knows the payable it belongs to by type and key and nothing else about it.
//!
//! Every write that moves a charge runs in one transaction with its status
//! log row; events are announced after the commit.

use laterite_core::query::{bind_values, build, insert_returning_id_on};
use laterite_core::sea_query;
use laterite_core::serde_json::{self, Value};
use laterite_core::sqlx;
use laterite_core::{AnyRowExt, Db, Events};
use sea_query::{Expr, Order, Query};
use serde::{Deserialize, Serialize};

use crate::events::{ChargeFailed, ChargePaid, ChargeRefunded};
use crate::schema::{PayCharges, PayMethods, PayPayments, PayStatusLog};

/// The status log's subject for a charge.
pub(crate) const CHARGE: &str = "charge";

/// Where a charge stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargeStatus {
    /// Nothing is with a gateway yet.
    Open,
    /// A payment is with a gateway, not yet settled.
    Pending,
    /// Paid in full.
    Paid,
    /// Everything paid was refunded.
    Refunded,
    /// The last attempt failed; it may be paid again.
    Failed,
    /// Cancelled before it was paid.
    Void,
}

impl ChargeStatus {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            ChargeStatus::Open => "open",
            ChargeStatus::Pending => "pending",
            ChargeStatus::Paid => "paid",
            ChargeStatus::Refunded => "refunded",
            ChargeStatus::Failed => "failed",
            ChargeStatus::Void => "void",
        }
    }

    /// The status a stored name means; `open` for an unknown one.
    pub fn parse(name: &str) -> Self {
        match name {
            "pending" => ChargeStatus::Pending,
            "paid" => ChargeStatus::Paid,
            "refunded" => ChargeStatus::Refunded,
            "failed" => ChargeStatus::Failed,
            "void" => ChargeStatus::Void,
            _ => ChargeStatus::Open,
        }
    }

    /// Whether a payment may still be taken for it.
    pub fn payable(self) -> bool {
        matches!(
            self,
            ChargeStatus::Open | ChargeStatus::Pending | ChargeStatus::Failed
        )
    }
}

/// Whether a payment row takes money in or gives it back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentKind {
    /// Money from the customer.
    #[default]
    Payment,
    /// Money back to the customer.
    Refund,
}

impl PaymentKind {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            PaymentKind::Payment => "payment",
            PaymentKind::Refund => "refund",
        }
    }

    fn parse(name: &str) -> Self {
        if name == "refund" {
            PaymentKind::Refund
        } else {
            PaymentKind::Payment
        }
    }
}

/// Where a payment stands with its gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentState {
    /// Started; the gateway has not settled it.
    #[default]
    Pending,
    /// Settled: the money moved.
    Succeeded,
    /// Refused or abandoned.
    Failed,
}

impl PaymentState {
    /// The stored name.
    pub fn as_str(self) -> &'static str {
        match self {
            PaymentState::Pending => "pending",
            PaymentState::Succeeded => "succeeded",
            PaymentState::Failed => "failed",
        }
    }

    fn parse(name: &str) -> Self {
        match name {
            "succeeded" => PaymentState::Succeeded,
            "failed" => PaymentState::Failed,
            _ => PaymentState::Pending,
        }
    }
}

/// Who pays.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Customer {
    /// Their name.
    pub name: String,
    /// Where receipts go, and what a guest looks an invoice up by.
    pub email: String,
    /// ISO 3166-1 alpha-2, such as `DE`; empty when not known.
    pub country: String,
    /// A VAT or other tax id, kept on an invoice; empty when none.
    pub tax_id: String,
}

impl Customer {
    /// A customer with a name and an email.
    pub fn new(name: impl Into<String>, email: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            email: email.into(),
            ..Self::default()
        }
    }

    /// With a country, ISO 3166-1 alpha-2.
    pub fn country(mut self, country: impl Into<String>) -> Self {
        self.country = country.into();
        self
    }

    /// With a tax id.
    pub fn tax_id(mut self, tax_id: impl Into<String>) -> Self {
        self.tax_id = tax_id.into();
        self
    }
}

/// A record in another plugin that a line or an invoice is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Related {
    /// What kind of record, as its owner names it: `acme.shop.product`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Its key, as text.
    pub id: String,
}

/// What a charge pays for: a record its owner names by type and key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PayableRef {
    /// What kind of record: `acme.shop.order`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Its key, as text: `1042`.
    pub key: String,
}

/// One line of what is charged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Line {
    /// What is charged for.
    pub description: String,
    /// How many, at least 1.
    pub quantity: i64,
    /// The price of one, in minor units.
    pub unit_amount: i64,
    /// The record the line is about, when there is one.
    #[serde(default)]
    pub related: Option<Related>,
}

impl Line {
    /// `quantity` of `description` at `unit_amount` minor units each.
    pub fn new(description: impl Into<String>, quantity: i64, unit_amount: i64) -> Self {
        Self {
            description: description.into(),
            quantity,
            unit_amount,
            related: None,
        }
    }

    /// About the record `id` of kind `kind`.
    pub fn related(mut self, kind: impl Into<String>, id: impl Into<String>) -> Self {
        self.related = Some(Related {
            kind: kind.into(),
            id: id.into(),
        });
        self
    }

    /// The line's total, in minor units.
    pub fn total(&self) -> i64 {
        self.quantity.saturating_mul(self.unit_amount)
    }
}

/// What another plugin asks to be paid: a charge is made from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChargeRequest {
    /// How much, in minor units.
    pub amount: i64,
    /// ISO 4217, such as `EUR`.
    pub currency: String,
    /// What the customer reads it is for.
    pub description: String,
    /// The lines behind the amount, kept as given; may be empty.
    pub lines: Vec<Line>,
    /// Who pays.
    pub customer: Customer,
    /// The record being paid for.
    pub payable: Option<PayableRef>,
    /// Where the customer goes once back from paying.
    pub return_url: Option<String>,
}

impl ChargeRequest {
    /// A charge of `amount` minor units of `currency` for `description`.
    pub fn new(amount: i64, currency: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            amount,
            currency: currency.into(),
            description: description.into(),
            lines: Vec::new(),
            customer: Customer::default(),
            payable: None,
            return_url: None,
        }
    }

    /// A charge for the sum of `lines`.
    pub fn for_lines(
        currency: impl Into<String>,
        description: impl Into<String>,
        lines: Vec<Line>,
    ) -> Self {
        let amount = lines.iter().map(Line::total).sum();
        let mut request = Self::new(amount, currency, description);
        request.lines = lines;
        request
    }

    /// With another line, kept for the record; the amount stays as set.
    pub fn line(mut self, line: Line) -> Self {
        self.lines.push(line);
        self
    }

    /// Paid by `customer`.
    pub fn customer(mut self, customer: Customer) -> Self {
        self.customer = customer;
        self
    }

    /// Paying for the record `key` of kind `kind`.
    pub fn payable(mut self, kind: impl Into<String>, key: impl Into<String>) -> Self {
        self.payable = Some(PayableRef {
            kind: kind.into(),
            key: key.into(),
        });
        self
    }

    /// Sending the customer to `url` once back from paying.
    pub fn return_url(mut self, url: impl Into<String>) -> Self {
        self.return_url = Some(url.into());
        self
    }
}

/// A charge just made.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Created {
    /// Its row id.
    pub id: i64,
    /// Its public hash, for the link a customer pays from.
    pub hash: String,
}

/// A charge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Charge {
    /// Row id.
    pub id: i64,
    /// Its public hash.
    pub hash: String,
    /// Where it stands.
    pub status: ChargeStatus,
    /// How much, minor units.
    pub amount: i64,
    /// ISO 4217.
    pub currency: String,
    /// The tax a gateway reported charging, minor units.
    pub tax: i64,
    /// What it is for.
    pub description: String,
    /// The lines behind it, as given.
    pub lines: Vec<Line>,
    /// Who pays.
    pub customer: Customer,
    /// The record being paid for.
    pub payable: Option<PayableRef>,
    /// The gateway last chosen to pay it.
    pub gateway: Option<String>,
    /// Where the customer goes once back from paying.
    pub return_url: Option<String>,
    /// When it was paid, RFC 3339 UTC.
    pub paid_at: Option<String>,
    /// When it was made, RFC 3339 UTC.
    pub created_at: String,
}

/// One payment or refund of a charge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Payment {
    /// Row id.
    pub id: i64,
    /// The charge it is for.
    pub charge_id: i64,
    /// The gateway's code.
    pub gateway: String,
    /// The gateway's id for it.
    pub reference: String,
    /// Payment or refund.
    pub kind: PaymentKind,
    /// Minor units.
    pub amount: i64,
    /// ISO 4217.
    pub currency: String,
    /// The tax the gateway reported, minor units.
    pub tax: i64,
    /// Where it stands.
    pub state: PaymentState,
    /// What a client-side checkout needs, while it is pending.
    pub client: Option<Value>,
    /// How often the reconcile job asked about it.
    pub checks: i64,
    /// When the reconcile job last asked, RFC 3339 UTC.
    pub checked_at: Option<String>,
    /// When it was started, RFC 3339 UTC.
    pub created_at: String,
}

/// One change of a charge's or an invoice's status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct LogEntry {
    /// The status it moved to, as stored.
    pub status: String,
    /// Why, in words.
    pub comment: String,
    /// Who moved it.
    pub actor: String,
    /// When, RFC 3339 UTC.
    pub created_at: String,
}

/// A payment method: a registered gateway offered to customers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Method {
    /// Row id.
    pub id: i64,
    /// The gateway's code at `rainmill.pay.gateway`.
    pub gateway: String,
    /// What the customer reads.
    pub label: String,
    /// Whether customers are offered it.
    pub enabled: bool,
    /// Its place in the list, lowest first.
    pub sort_order: i64,
}

/// What a gateway reports about one payment or refund: the answer to
/// `webhook`, `status`, `confirm` and `refund`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PaymentReport {
    /// The gateway's id for the payment or refund.
    pub reference: String,
    /// The charge's hash; needed when the reference is new to Pay.
    #[serde(default)]
    pub charge_hash: Option<String>,
    /// Payment or refund.
    #[serde(default)]
    pub kind: PaymentKind,
    /// Where it stands.
    pub state: PaymentState,
    /// Minor units.
    pub amount: i64,
    /// ISO 4217.
    pub currency: String,
    /// The tax the gateway charged, minor units.
    #[serde(default)]
    pub tax: i64,
}

impl PaymentReport {
    /// A report of `reference` in `state` for `amount` minor units of `currency`.
    pub fn new(
        reference: impl Into<String>,
        state: PaymentState,
        amount: i64,
        currency: impl Into<String>,
    ) -> Self {
        Self {
            reference: reference.into(),
            charge_hash: None,
            kind: PaymentKind::Payment,
            state,
            amount,
            currency: currency.into(),
            tax: 0,
        }
    }

    /// For the charge with `hash`.
    pub fn charge(mut self, hash: impl Into<String>) -> Self {
        self.charge_hash = Some(hash.into());
        self
    }

    /// A refund rather than a payment.
    pub fn refund(mut self) -> Self {
        self.kind = PaymentKind::Refund;
        self
    }

    /// With the tax the gateway charged.
    pub fn tax(mut self, tax: i64) -> Self {
        self.tax = tax;
        self
    }
}

/// What recording a report did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Recorded {
    /// The payment row.
    pub payment_id: i64,
    /// The charge it is for.
    pub charge_id: i64,
    /// Whether anything was written: `false` for a report already recorded.
    pub changed: bool,
    /// The charge's status afterwards.
    pub status: ChargeStatus,
}

/// Why a write was refused.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PayError {
    /// No charge or invoice matches.
    #[error("not found")]
    NotFound,
    /// The request or report is not one Pay can take.
    #[error("{0}")]
    Invalid(String),
    /// The status does not allow it.
    #[error("it is {0}")]
    Status(&'static str),
    /// The database refused.
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// A charge or an invoice looked up by its id or its hash.
#[derive(Debug, Clone, Copy)]
pub enum Key<'a> {
    /// The row id.
    Id(i64),
    /// The public hash.
    Hash(&'a str),
}

impl From<i64> for Key<'_> {
    fn from(id: i64) -> Self {
        Key::Id(id)
    }
}

impl<'a> From<&'a str> for Key<'a> {
    fn from(hash: &'a str) -> Self {
        Key::Hash(hash)
    }
}

impl<'a> From<&'a String> for Key<'a> {
    fn from(hash: &'a String) -> Self {
        Key::Hash(hash)
    }
}

/// Now, RFC 3339 UTC to the second: how every time is stored.
pub(crate) fn now() -> String {
    stamp(chrono::Utc::now())
}

pub(crate) fn stamp(at: chrono::DateTime<chrono::Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// 24 random bytes as hex.
pub(crate) fn random_hash() -> String {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).expect("the system's random source is available");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A currency code as stored, or why it is not one.
pub(crate) fn currency_code(currency: &str) -> Result<String, PayError> {
    let code = currency.trim().to_ascii_uppercase();
    if code.len() == 3 && code.chars().all(|c| c.is_ascii_alphabetic()) {
        Ok(code)
    } else {
        Err(PayError::Invalid(format!(
            "`{currency}` is not an ISO 4217 currency code"
        )))
    }
}

/// The pause before the reconcile job asks about a pending payment again,
/// after it asked `checks` times: 5 minutes, 30 minutes, 2 hours, then
/// every 12 hours.
pub fn backoff(checks: i64) -> chrono::Duration {
    match checks {
        i64::MIN..=0 => chrono::Duration::minutes(5),
        1 => chrono::Duration::minutes(30),
        2 => chrono::Duration::hours(2),
        _ => chrono::Duration::hours(12),
    }
}

const CHARGE_COLUMNS: [PayCharges; 17] = [
    PayCharges::Id,
    PayCharges::Hash,
    PayCharges::Status,
    PayCharges::Amount,
    PayCharges::Currency,
    PayCharges::Tax,
    PayCharges::Description,
    PayCharges::Lines,
    PayCharges::CustomerName,
    PayCharges::CustomerEmail,
    PayCharges::CustomerCountry,
    PayCharges::PayableType,
    PayCharges::PayableKey,
    PayCharges::Gateway,
    PayCharges::ReturnUrl,
    PayCharges::PaidAt,
    PayCharges::CreatedAt,
];

const PAYMENT_COLUMNS: [PayPayments; 13] = [
    PayPayments::Id,
    PayPayments::ChargeId,
    PayPayments::Gateway,
    PayPayments::Reference,
    PayPayments::Kind,
    PayPayments::Amount,
    PayPayments::Currency,
    PayPayments::Tax,
    PayPayments::State,
    PayPayments::Client,
    PayPayments::Checks,
    PayPayments::CheckedAt,
    PayPayments::CreatedAt,
];

pub(crate) fn text(r: &sqlx::any::AnyRow, c: &str) -> String {
    r.get_text_opt(c).ok().flatten().unwrap_or_default()
}

pub(crate) fn opt_text(r: &sqlx::any::AnyRow, c: &str) -> Option<String> {
    r.get_text_opt(c).ok().flatten().filter(|s| !s.is_empty())
}

fn charge_from(r: &sqlx::any::AnyRow) -> Charge {
    Charge {
        id: r.get_int("id").unwrap_or_default(),
        hash: text(r, "hash"),
        status: ChargeStatus::parse(&text(r, "status")),
        amount: r.get_int("amount").unwrap_or_default(),
        currency: text(r, "currency"),
        tax: r.get_int("tax").unwrap_or_default(),
        description: text(r, "description"),
        lines: opt_text(r, "lines")
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default(),
        customer: Customer {
            name: text(r, "customer_name"),
            email: text(r, "customer_email"),
            country: text(r, "customer_country"),
            tax_id: String::new(),
        },
        payable: match (opt_text(r, "payable_type"), opt_text(r, "payable_key")) {
            (Some(kind), Some(key)) => Some(PayableRef { kind, key }),
            _ => None,
        },
        gateway: opt_text(r, "gateway"),
        return_url: opt_text(r, "return_url"),
        paid_at: opt_text(r, "paid_at"),
        created_at: text(r, "created_at"),
    }
}

fn payment_from(r: &sqlx::any::AnyRow) -> Payment {
    Payment {
        id: r.get_int("id").unwrap_or_default(),
        charge_id: r.get_int("charge_id").unwrap_or_default(),
        gateway: text(r, "gateway"),
        reference: text(r, "reference"),
        kind: PaymentKind::parse(&text(r, "kind")),
        amount: r.get_int("amount").unwrap_or_default(),
        currency: text(r, "currency"),
        tax: r.get_int("tax").unwrap_or_default(),
        state: PaymentState::parse(&text(r, "state")),
        client: opt_text(r, "client").and_then(|s| serde_json::from_str(&s).ok()),
        checks: r.get_int("checks").unwrap_or_default(),
        checked_at: opt_text(r, "checked_at"),
        created_at: text(r, "created_at"),
    }
}

/// Checks `request` and answers its currency code as stored.
fn checked(request: &ChargeRequest) -> Result<String, PayError> {
    let currency = currency_code(&request.currency)?;
    if request.amount < 0 {
        return Err(PayError::Invalid(
            "a charge's amount is not negative".into(),
        ));
    }
    if request
        .lines
        .iter()
        .any(|l| l.quantity < 1 || l.unit_amount < 0)
    {
        return Err(PayError::Invalid(
            "a line's quantity is at least 1 and its price is not negative".into(),
        ));
    }
    Ok(currency)
}

/// Makes an open charge from `request` and answers its id and hash.
/// Refused: a negative amount, a line with a quantity under 1 or a negative
/// price, a currency that is not three letters.
pub async fn create_charge(db: &Db, request: &ChargeRequest) -> Result<Created, PayError> {
    let mut tx = db.pool.begin().await?;
    let created = create_charge_on(&mut tx, db, request).await?;
    tx.commit().await?;
    Ok(created)
}

/// [`create_charge`] inside the caller's transaction.
pub(crate) async fn create_charge_on(
    tx: &mut sqlx::Transaction<'_, sqlx::Any>,
    db: &Db,
    request: &ChargeRequest,
) -> Result<Created, PayError> {
    let currency = checked(request)?;
    let hash = random_hash();
    let at = now();
    let c = &request.customer;
    let (payable_type, payable_key) = match &request.payable {
        Some(p) => (Some(p.kind.clone()), Some(p.key.clone())),
        None => (None, None),
    };
    let lines = serde_json::to_string(&request.lines).unwrap_or_else(|_| "[]".into());
    let insert = Query::insert()
        .into_table(PayCharges::Table)
        .columns([
            PayCharges::Hash,
            PayCharges::Status,
            PayCharges::Amount,
            PayCharges::Currency,
            PayCharges::Description,
            PayCharges::Lines,
            PayCharges::CustomerName,
            PayCharges::CustomerEmail,
            PayCharges::CustomerCountry,
            PayCharges::PayableType,
            PayCharges::PayableKey,
            PayCharges::ReturnUrl,
            PayCharges::CreatedAt,
            PayCharges::UpdatedAt,
        ])
        .values_panic([
            hash.clone().into(),
            ChargeStatus::Open.as_str().into(),
            request.amount.into(),
            currency.into(),
            request.description.trim().to_string().into(),
            lines.into(),
            c.name.trim().to_string().into(),
            c.email.trim().to_string().into(),
            c.country.trim().to_ascii_uppercase().into(),
            payable_type.into(),
            payable_key.into(),
            request.return_url.clone().into(),
            at.clone().into(),
            at.into(),
        ])
        .to_owned();
    let id = insert_returning_id_on(db.backend, tx, insert, PayCharges::Id).await?;
    log_on(
        tx,
        db,
        CHARGE,
        id,
        ChargeStatus::Open.as_str(),
        "Created",
        "system",
    )
    .await?;
    Ok(Created { id, hash })
}

/// Writes a status log row for `subject` (`charge` or `invoice`) `id`.
pub(crate) async fn log_on(
    tx: &mut sqlx::Transaction<'_, sqlx::Any>,
    db: &Db,
    subject: &str,
    id: i64,
    status: &str,
    comment: &str,
    actor: &str,
) -> Result<(), sqlx::Error> {
    let (sql, values) = build(
        db.backend,
        Query::insert()
            .into_table(PayStatusLog::Table)
            .columns([
                PayStatusLog::Subject,
                PayStatusLog::SubjectId,
                PayStatusLog::Status,
                PayStatusLog::Comment,
                PayStatusLog::Actor,
                PayStatusLog::CreatedAt,
            ])
            .values_panic([
                subject.into(),
                id.into(),
                status.into(),
                comment.into(),
                actor.into(),
                now().into(),
            ])
            .to_owned(),
    );
    bind_values(sqlx::query(&sql), values)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

fn charge_select(key: Key<'_>) -> sea_query::SelectStatement {
    let mut select = Query::select();
    select.columns(CHARGE_COLUMNS).from(PayCharges::Table);
    match key {
        Key::Id(id) => select.and_where(Expr::col(PayCharges::Id).eq(id)),
        Key::Hash(hash) => select.and_where(Expr::col(PayCharges::Hash).eq(hash)),
    };
    select
}

/// The charge with this id or hash.
pub async fn charge<'a>(db: &Db, key: impl Into<Key<'a>>) -> Result<Option<Charge>, sqlx::Error> {
    let key = key.into();
    if matches!(key, Key::Hash(h) if h.trim().is_empty()) {
        return Ok(None);
    }
    let (sql, values) = build(db.backend, charge_select(key));
    let row = bind_values(sqlx::query(&sql), values)
        .fetch_optional(&db.pool)
        .await?;
    Ok(row.as_ref().map(charge_from))
}

/// The charges made for the record `key` of kind `kind`, newest first.
pub async fn charges_for(db: &Db, kind: &str, key: &str) -> Result<Vec<Charge>, sqlx::Error> {
    let (sql, values) = build(
        db.backend,
        Query::select()
            .columns(CHARGE_COLUMNS)
            .from(PayCharges::Table)
            .and_where(Expr::col(PayCharges::PayableType).eq(kind))
            .and_where(Expr::col(PayCharges::PayableKey).eq(key))
            .order_by(PayCharges::Id, Order::Desc)
            .to_owned(),
    );
    let rows = bind_values(sqlx::query(&sql), values)
        .fetch_all(&db.pool)
        .await?;
    Ok(rows.iter().map(charge_from).collect())
}

fn payments_select() -> sea_query::SelectStatement {
    Query::select()
        .columns(PAYMENT_COLUMNS)
        .from(PayPayments::Table)
        .to_owned()
}

/// A charge's payments and refunds, oldest first.
pub async fn payments(db: &Db, charge_id: i64) -> Result<Vec<Payment>, sqlx::Error> {
    let (sql, values) = build(
        db.backend,
        payments_select()
            .and_where(Expr::col(PayPayments::ChargeId).eq(charge_id))
            .order_by(PayPayments::Id, Order::Asc)
            .to_owned(),
    );
    let rows = bind_values(sqlx::query(&sql), values)
        .fetch_all(&db.pool)
        .await?;
    Ok(rows.iter().map(payment_from).collect())
}

/// The payment `reference` of `gateway`.
pub async fn payment(
    db: &Db,
    gateway: &str,
    reference: &str,
) -> Result<Option<Payment>, sqlx::Error> {
    let (sql, values) = build(
        db.backend,
        payments_select()
            .and_where(Expr::col(PayPayments::Gateway).eq(gateway))
            .and_where(Expr::col(PayPayments::Reference).eq(reference))
            .to_owned(),
    );
    let row = bind_values(sqlx::query(&sql), values)
        .fetch_optional(&db.pool)
        .await?;
    Ok(row.as_ref().map(payment_from))
}

/// Pending payments the reconcile job is due to ask about at `at` (RFC 3339
/// UTC), the longest waiting first, at most `limit`.
pub async fn due_checks(db: &Db, at: &str, limit: u64) -> Result<Vec<Payment>, sqlx::Error> {
    let (sql, values) = build(
        db.backend,
        payments_select()
            .and_where(Expr::col(PayPayments::State).eq(PaymentState::Pending.as_str()))
            .and_where(Expr::col(PayPayments::NextCheckAt).lte(at))
            .order_by(PayPayments::NextCheckAt, Order::Asc)
            .limit(limit)
            .to_owned(),
    );
    let rows = bind_values(sqlx::query(&sql), values)
        .fetch_all(&db.pool)
        .await?;
    Ok(rows.iter().map(payment_from).collect())
}

/// Notes that the reconcile job asked about payment `id`, and when it asks
/// next (see [`backoff`]).
pub async fn mark_checked(db: &Db, id: i64, checks_before: i64) -> Result<(), sqlx::Error> {
    let at = chrono::Utc::now();
    let checks = checks_before + 1;
    let (sql, values) = build(
        db.backend,
        Query::update()
            .table(PayPayments::Table)
            .value(PayPayments::Checks, checks)
            .value(PayPayments::CheckedAt, stamp(at))
            .value(PayPayments::NextCheckAt, stamp(at + backoff(checks)))
            .and_where(Expr::col(PayPayments::Id).eq(id))
            .to_owned(),
    );
    bind_values(sqlx::query(&sql), values)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// Keeps what the theme's script needs to finish a client-side checkout on
/// payment `id`.
pub async fn set_client(db: &Db, id: i64, client: &Value) -> Result<(), sqlx::Error> {
    let (sql, values) = build(
        db.backend,
        Query::update()
            .table(PayPayments::Table)
            .value(PayPayments::Client, client.to_string())
            .and_where(Expr::col(PayPayments::Id).eq(id))
            .to_owned(),
    );
    bind_values(sqlx::query(&sql), values)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// Notes `gateway` as the one the customer chose for charge `id`.
pub async fn set_gateway(db: &Db, id: i64, gateway: &str) -> Result<(), sqlx::Error> {
    let (sql, values) = build(
        db.backend,
        Query::update()
            .table(PayCharges::Table)
            .value(PayCharges::Gateway, gateway)
            .value(PayCharges::UpdatedAt, now())
            .and_where(Expr::col(PayCharges::Id).eq(id))
            .to_owned(),
    );
    bind_values(sqlx::query(&sql), values)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// The status changes of `subject` (`charge` or `invoice`) `id`, oldest first.
pub(crate) async fn log_of(db: &Db, subject: &str, id: i64) -> Result<Vec<LogEntry>, sqlx::Error> {
    let (sql, values) = build(
        db.backend,
        Query::select()
            .columns([
                PayStatusLog::Status,
                PayStatusLog::Comment,
                PayStatusLog::Actor,
                PayStatusLog::CreatedAt,
            ])
            .from(PayStatusLog::Table)
            .and_where(Expr::col(PayStatusLog::Subject).eq(subject))
            .and_where(Expr::col(PayStatusLog::SubjectId).eq(id))
            .order_by(PayStatusLog::Id, Order::Asc)
            .to_owned(),
    );
    let rows = bind_values(sqlx::query(&sql), values)
        .fetch_all(&db.pool)
        .await?;
    Ok(rows
        .iter()
        .map(|r| LogEntry {
            status: text(r, "status"),
            comment: text(r, "comment"),
            actor: text(r, "actor"),
            created_at: text(r, "created_at"),
        })
        .collect())
}

/// A charge's status changes, oldest first.
pub async fn charge_log(db: &Db, charge_id: i64) -> Result<Vec<LogEntry>, sqlx::Error> {
    log_of(db, CHARGE, charge_id).await
}

/// The payment methods, in their order; only the enabled ones when asked.
pub async fn methods(db: &Db, enabled_only: bool) -> Result<Vec<Method>, sqlx::Error> {
    let (sql, values) = {
        let mut select = Query::select();
        select
            .columns([
                PayMethods::Id,
                PayMethods::Gateway,
                PayMethods::Label,
                PayMethods::Enabled,
                PayMethods::SortOrder,
            ])
            .from(PayMethods::Table)
            .order_by(PayMethods::SortOrder, Order::Asc)
            .order_by(PayMethods::Id, Order::Asc);
        if enabled_only {
            select.and_where(Expr::col(PayMethods::Enabled).eq(1));
        }
        build(db.backend, select)
    };
    let rows = bind_values(sqlx::query(&sql), values)
        .fetch_all(&db.pool)
        .await?;
    Ok(rows
        .iter()
        .map(|r| Method {
            id: r.get_int("id").unwrap_or_default(),
            gateway: text(r, "gateway"),
            label: text(r, "label"),
            enabled: r.get_bool("enabled").unwrap_or(false),
            sort_order: r.get_int("sort_order").unwrap_or_default(),
        })
        .collect())
}

/// Adds a payment method for `gateway`, or relabels, reorders, enables or
/// disables the one there is. Answers its id.
pub async fn save_method(
    db: &Db,
    gateway: &str,
    label: &str,
    enabled: bool,
    sort_order: i32,
) -> Result<i64, sqlx::Error> {
    let at = now();
    if let Some(found) = methods(db, false)
        .await?
        .into_iter()
        .find(|m| m.gateway == gateway)
    {
        let (sql, values) = build(
            db.backend,
            Query::update()
                .table(PayMethods::Table)
                .value(PayMethods::Label, label)
                .value(PayMethods::Enabled, i32::from(enabled))
                .value(PayMethods::SortOrder, sort_order)
                .value(PayMethods::UpdatedAt, at)
                .and_where(Expr::col(PayMethods::Id).eq(found.id))
                .to_owned(),
        );
        bind_values(sqlx::query(&sql), values)
            .execute(&db.pool)
            .await?;
        return Ok(found.id);
    }
    let insert = Query::insert()
        .into_table(PayMethods::Table)
        .columns([
            PayMethods::Gateway,
            PayMethods::Label,
            PayMethods::Enabled,
            PayMethods::SortOrder,
            PayMethods::CreatedAt,
            PayMethods::UpdatedAt,
        ])
        .values_panic([
            gateway.into(),
            label.into(),
            i32::from(enabled).into(),
            sort_order.into(),
            at.clone().into(),
            at.into(),
        ])
        .to_owned();
    laterite_core::query::insert_returning_id(db, insert, PayMethods::Id).await
}

/// The status a charge holding `payments` moves to, if it moves.
fn next_status(charge: &Charge, payments: &[Payment]) -> Option<ChargeStatus> {
    let counted = |kind: PaymentKind| -> i64 {
        payments
            .iter()
            .filter(|p| {
                p.kind == kind
                    && p.state == PaymentState::Succeeded
                    && p.currency.eq_ignore_ascii_case(&charge.currency)
            })
            .map(|p| p.amount)
            .sum()
    };
    let (paid, refunded) = (counted(PaymentKind::Payment), counted(PaymentKind::Refund));
    let taken: Vec<&Payment> = payments
        .iter()
        .filter(|p| p.kind == PaymentKind::Payment)
        .collect();
    let any_paid = taken.iter().any(|p| p.state == PaymentState::Succeeded);
    let next = match charge.status {
        s if s.payable() => {
            if any_paid && paid >= charge.amount {
                ChargeStatus::Paid
            } else if taken.iter().any(|p| p.state == PaymentState::Pending) {
                ChargeStatus::Pending
            } else if taken
                .last()
                .is_some_and(|p| p.state == PaymentState::Failed)
            {
                ChargeStatus::Failed
            } else {
                ChargeStatus::Open
            }
        }
        ChargeStatus::Paid if refunded > 0 && refunded >= paid => ChargeStatus::Refunded,
        other => other,
    };
    (next != charge.status).then_some(next)
}

/// Records what a gateway reported about a payment or refund, once: the same
/// report again changes nothing, and a settled payment never moves again.
/// The charge moves with it in the same transaction, each change written to
/// the status log as `actor`: paid once its successful payments cover the
/// amount, refunded once refunds cover what was paid, pending or failed with
/// its latest attempt. The events follow the commit when `events` is given.
pub async fn record_payment(
    db: &Db,
    events: Option<&Events>,
    gateway: &str,
    report: &PaymentReport,
    actor: &str,
) -> Result<Recorded, PayError> {
    let reference = report.reference.trim();
    if reference.is_empty() {
        return Err(PayError::Invalid(
            "a payment report needs a reference".into(),
        ));
    }
    if report.amount < 0 || report.tax < 0 {
        return Err(PayError::Invalid("an amount is not negative".into()));
    }
    let raw = serde_json::to_string(report).unwrap_or_default();
    let at = chrono::Utc::now();
    let mut tx = db.pool.begin().await?;

    let (sql, values) = build(
        db.backend,
        payments_select()
            .and_where(Expr::col(PayPayments::Gateway).eq(gateway))
            .and_where(Expr::col(PayPayments::Reference).eq(reference))
            .to_owned(),
    );
    let existing = bind_values(sqlx::query(&sql), values)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(payment_from);

    let (payment_id, charge_id, changed) = match existing {
        Some(found) => {
            let same = report.state == found.state
                && report.amount == found.amount
                && report.tax == found.tax;
            // Only a pending payment moves; a settled or failed one stays.
            if same || found.state != PaymentState::Pending {
                (found.id, found.charge_id, false)
            } else {
                let (sql, values) = {
                    let mut update = Query::update();
                    update
                        .table(PayPayments::Table)
                        .value(PayPayments::State, report.state.as_str())
                        .value(PayPayments::Amount, report.amount)
                        .value(PayPayments::Tax, report.tax)
                        .value(PayPayments::Raw, raw.clone())
                        .value(PayPayments::UpdatedAt, stamp(at))
                        .and_where(Expr::col(PayPayments::Id).eq(found.id));
                    if report.state != PaymentState::Pending {
                        update.value(PayPayments::Client, Option::<String>::None);
                    }
                    build(db.backend, update)
                };
                bind_values(sqlx::query(&sql), values)
                    .execute(&mut *tx)
                    .await?;
                (found.id, found.charge_id, true)
            }
        }
        None => {
            let hash = report.charge_hash.as_deref().unwrap_or_default();
            let (sql, values) = build(db.backend, charge_select(Key::Hash(hash)));
            let Some(charge) = bind_values(sqlx::query(&sql), values)
                .fetch_optional(&mut *tx)
                .await?
                .as_ref()
                .map(charge_from)
            else {
                return Err(PayError::NotFound);
            };
            let insert = Query::insert()
                .into_table(PayPayments::Table)
                .columns([
                    PayPayments::ChargeId,
                    PayPayments::Gateway,
                    PayPayments::Reference,
                    PayPayments::Kind,
                    PayPayments::Amount,
                    PayPayments::Currency,
                    PayPayments::Tax,
                    PayPayments::State,
                    PayPayments::Raw,
                    PayPayments::NextCheckAt,
                    PayPayments::CreatedAt,
                    PayPayments::UpdatedAt,
                ])
                .values_panic([
                    charge.id.into(),
                    gateway.into(),
                    reference.into(),
                    report.kind.as_str().into(),
                    report.amount.into(),
                    report.currency.trim().to_ascii_uppercase().into(),
                    report.tax.into(),
                    report.state.as_str().into(),
                    raw.clone().into(),
                    stamp(at + backoff(0)).into(),
                    stamp(at).into(),
                    stamp(at).into(),
                ])
                .to_owned();
            let id = insert_returning_id_on(db.backend, &mut tx, insert, PayPayments::Id).await?;
            (id, charge.id, true)
        }
    };

    let (sql, values) = build(db.backend, charge_select(Key::Id(charge_id)));
    let charge = bind_values(sqlx::query(&sql), values)
        .fetch_optional(&mut *tx)
        .await?
        .as_ref()
        .map(charge_from)
        .ok_or(PayError::NotFound)?;
    let mut status = charge.status;
    let mut moved: Option<ChargeStatus> = None;
    if changed {
        let (sql, values) = build(
            db.backend,
            payments_select()
                .and_where(Expr::col(PayPayments::ChargeId).eq(charge_id))
                .order_by(PayPayments::Id, Order::Asc)
                .to_owned(),
        );
        let all: Vec<Payment> = bind_values(sqlx::query(&sql), values)
            .fetch_all(&mut *tx)
            .await?
            .iter()
            .map(payment_from)
            .collect();
        if let Some(next) = next_status(&charge, &all) {
            let (sql, values) = {
                let mut update = Query::update();
                update
                    .table(PayCharges::Table)
                    .value(PayCharges::Status, next.as_str())
                    .value(PayCharges::UpdatedAt, stamp(at))
                    .and_where(Expr::col(PayCharges::Id).eq(charge_id));
                if next == ChargeStatus::Paid {
                    update
                        .value(PayCharges::PaidAt, stamp(at))
                        .value(PayCharges::Gateway, gateway);
                    // A merchant of record reports the tax it charged.
                    if charge.tax == 0 && report.tax > 0 && report.kind == PaymentKind::Payment {
                        update.value(PayCharges::Tax, report.tax);
                    }
                }
                build(db.backend, update)
            };
            bind_values(sqlx::query(&sql), values)
                .execute(&mut *tx)
                .await?;
            let comment = match next {
                ChargeStatus::Paid => format!("Paid through {gateway} ({reference})"),
                ChargeStatus::Refunded => format!("Refunded through {gateway} ({reference})"),
                ChargeStatus::Pending => format!("Payment started with {gateway} ({reference})"),
                ChargeStatus::Failed => format!("Payment failed with {gateway} ({reference})"),
                _ => format!("{gateway} ({reference})"),
            };
            log_on(
                &mut tx,
                db,
                CHARGE,
                charge_id,
                next.as_str(),
                &comment,
                actor,
            )
            .await?;
            status = next;
            moved = Some(next);
        }
    }
    tx.commit().await?;

    if let (Some(events), Some(next)) = (events, moved) {
        let mut after = charge.clone();
        after.status = next;
        if next == ChargeStatus::Paid && charge.tax == 0 && report.tax > 0 {
            after.tax = report.tax;
        }
        match next {
            ChargeStatus::Paid => events.emit(&ChargePaid::of(&after, gateway)).await,
            ChargeStatus::Refunded => events.emit(&ChargeRefunded::of(&after, gateway)).await,
            ChargeStatus::Failed => {
                events
                    .emit(&ChargeFailed::of(&after, gateway, reference))
                    .await
            }
            _ => {}
        }
    }
    Ok(Recorded {
        payment_id,
        charge_id,
        changed,
        status,
    })
}

/// Voids a charge that is not yet paid, logging `comment` as `actor`.
/// Refused for one paid, refunded or already void.
pub async fn void_charge(db: &Db, id: i64, comment: &str, actor: &str) -> Result<(), PayError> {
    let mut tx = db.pool.begin().await?;
    void_charge_on(&mut tx, db, id, comment, actor).await?;
    tx.commit().await?;
    Ok(())
}

/// [`void_charge`] inside the caller's transaction.
pub(crate) async fn void_charge_on(
    tx: &mut sqlx::Transaction<'_, sqlx::Any>,
    db: &Db,
    id: i64,
    comment: &str,
    actor: &str,
) -> Result<(), PayError> {
    let (sql, values) = build(db.backend, charge_select(Key::Id(id)));
    let charge = bind_values(sqlx::query(&sql), values)
        .fetch_optional(&mut **tx)
        .await?
        .as_ref()
        .map(charge_from)
        .ok_or(PayError::NotFound)?;
    if !charge.status.payable() {
        return Err(PayError::Status(charge.status.as_str()));
    }
    let (sql, values) = build(
        db.backend,
        Query::update()
            .table(PayCharges::Table)
            .value(PayCharges::Status, ChargeStatus::Void.as_str())
            .value(PayCharges::UpdatedAt, now())
            .and_where(Expr::col(PayCharges::Id).eq(id))
            .to_owned(),
    );
    bind_values(sqlx::query(&sql), values)
        .execute(&mut **tx)
        .await?;
    let comment = match comment.trim() {
        "" => "Voided",
        words => words,
    };
    log_on(
        tx,
        db,
        CHARGE,
        id,
        ChargeStatus::Void.as_str(),
        comment,
        actor,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reconcile_job_asks_less_often_the_longer_a_payment_waits() {
        assert_eq!(backoff(0), chrono::Duration::minutes(5));
        assert_eq!(backoff(1), chrono::Duration::minutes(30));
        assert_eq!(backoff(2), chrono::Duration::hours(2));
        assert_eq!(backoff(3), chrono::Duration::hours(12));
        assert_eq!(backoff(40), chrono::Duration::hours(12));
    }

    #[test]
    fn a_hash_is_random_hex() {
        let (a, b) = (random_hash(), random_hash());
        assert_eq!(a.len(), 48);
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
