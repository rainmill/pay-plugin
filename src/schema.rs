//! Table and column identifiers, as `sea-query` `Iden` enums. The enum name
//! becomes the table name in snake_case.

use laterite_core::sea_query;
use sea_query::Iden;

/// What is to be paid: one charge.
#[derive(Iden, Clone, Copy)]
pub(crate) enum PayCharges {
    Table,
    Id,
    Hash,
    Status,
    Amount,
    Currency,
    Tax,
    Description,
    Lines,
    CustomerName,
    CustomerEmail,
    CustomerCountry,
    PayableType,
    PayableKey,
    Gateway,
    ReturnUrl,
    PaidAt,
    CreatedAt,
    UpdatedAt,
}

/// An invoice: the optional layer that owns a charge.
#[derive(Iden, Clone, Copy)]
pub(crate) enum PayInvoices {
    Table,
    Id,
    Number,
    Hash,
    Status,
    Currency,
    Subtotal,
    Tax,
    Total,
    CustomerName,
    CustomerEmail,
    CustomerCountry,
    CustomerTaxId,
    RelatedType,
    RelatedId,
    ChargeId,
    DueAt,
    PaidAt,
    CreatedAt,
    UpdatedAt,
}

/// One line of an invoice.
#[derive(Iden, Clone, Copy)]
pub(crate) enum PayInvoiceItems {
    Table,
    Id,
    InvoiceId,
    Description,
    Quantity,
    UnitAmount,
    Total,
    RelatedType,
    RelatedId,
    SortOrder,
}

/// One attempt to pay a charge, or one refund of it.
#[derive(Iden, Clone, Copy)]
pub(crate) enum PayPayments {
    Table,
    Id,
    ChargeId,
    Gateway,
    Reference,
    Kind,
    Amount,
    Currency,
    Tax,
    State,
    Raw,
    Client,
    Checks,
    CheckedAt,
    NextCheckAt,
    CreatedAt,
    UpdatedAt,
}

/// Each change of a charge's or an invoice's status.
#[derive(Iden, Clone, Copy)]
pub(crate) enum PayStatusLog {
    Table,
    Id,
    Subject,
    SubjectId,
    Status,
    Comment,
    Actor,
    CreatedAt,
}

/// The ways a customer may pay.
#[derive(Iden, Clone, Copy)]
pub(crate) enum PayMethods {
    Table,
    Id,
    Gateway,
    Label,
    Enabled,
    SortOrder,
    CreatedAt,
    UpdatedAt,
}
