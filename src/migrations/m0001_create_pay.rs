//! pay_charges, pay_payments, pay_status_log and pay_methods: what is to be
//! paid, each attempt to pay it, each change of status, and the ways a
//! customer may pay; then pay_invoices and pay_invoice_items, the optional
//! invoice layer over charges.

use laterite_core::sea_query;
use laterite_core::strata::*;
use sea_query::Alias;

pub struct Migration;

#[async_trait(?Send)]
impl laterite_core::Migration for Migration {
    fn name(&self) -> &str {
        "0001_create_pay"
    }
    async fn up(&self, s: &mut Schema<'_>) -> CoreResult<()> {
        let id = || {
            ColumnDef::new(Alias::new("id"))
                .big_integer()
                .not_null()
                .auto_increment()
                .primary_key()
                .to_owned()
        };
        let text = |name: &str| ColumnDef::new(Alias::new(name)).text().null().to_owned();
        let key = |name: &str| key_col(Alias::new(name)).null().to_owned();
        // Money in minor units of the row's currency.
        let amount = |name: &str| {
            ColumnDef::new(Alias::new(name))
                .big_integer()
                .not_null()
                .default(0)
                .to_owned()
        };
        let parent = |name: &str| {
            ColumnDef::new(Alias::new(name))
                .big_integer()
                .not_null()
                .to_owned()
        };
        s.exec(
            Table::create()
                .table(Alias::new("pay_charges"))
                .col(id())
                // The public link: random, never guessable.
                .col(key_col(Alias::new("hash")).not_null().unique_key())
                // open, pending, paid, refunded, failed or void.
                .col(key_col(Alias::new("status")).not_null().default("open"))
                .col(amount("amount"))
                // ISO 4217, such as EUR.
                .col(key_col(Alias::new("currency")).not_null())
                // The tax a gateway reported charging, as a merchant of record does.
                .col(amount("tax"))
                .col(text("description"))
                // The lines as the payable gave them, a JSON array.
                .col(text("lines"))
                .col(text("customer_name"))
                .col(key("customer_email"))
                // ISO 3166-1 alpha-2.
                .col(key("customer_country"))
                // What is being paid for, as its owner names it: `acme.shop.order` and `1042`.
                .col(key("payable_type"))
                .col(key("payable_key"))
                // The gateway last chosen to pay it.
                .col(key("gateway"))
                // Where the customer goes once back from paying.
                .col(text("return_url"))
                .col(text("paid_at"))
                .col(text("created_at"))
                .col(text("updated_at"))
                .to_owned(),
        )
        .await?;
        s.exec(
            Index::create()
                .name("pay_charges_payable")
                .table(Alias::new("pay_charges"))
                .col(Alias::new("payable_type"))
                .col(Alias::new("payable_key"))
                .to_owned(),
        )
        .await?;
        s.exec(
            Table::create()
                .table(Alias::new("pay_payments"))
                .col(id())
                .col(parent("charge_id"))
                .col(key_col(Alias::new("gateway")).not_null())
                // The provider's id for the payment or refund.
                .col(key_col(Alias::new("reference")).not_null())
                // payment or refund.
                .col(key_col(Alias::new("kind")).not_null().default("payment"))
                .col(amount("amount"))
                .col(key_col(Alias::new("currency")).not_null())
                .col(amount("tax"))
                // pending, succeeded or failed.
                .col(key_col(Alias::new("state")).not_null().default("pending"))
                // The provider's last word on it, JSON.
                .col(text("raw"))
                // What the theme's script needs to finish a client-side checkout, JSON.
                .col(text("client"))
                // How often the reconcile job asked the gateway, when last, and when next.
                .col(
                    ColumnDef::new(Alias::new("checks"))
                        .integer()
                        .not_null()
                        .default(0),
                )
                .col(text("checked_at"))
                .col(text("next_check_at"))
                .col(text("created_at"))
                .col(text("updated_at"))
                .to_owned(),
        )
        .await?;
        s.exec(
            Index::create()
                .name("pay_payments_reference")
                .table(Alias::new("pay_payments"))
                .col(Alias::new("gateway"))
                .col(Alias::new("reference"))
                .unique()
                .to_owned(),
        )
        .await?;
        s.exec(
            Index::create()
                .name("pay_payments_charge")
                .table(Alias::new("pay_payments"))
                .col(Alias::new("charge_id"))
                .to_owned(),
        )
        .await?;
        s.exec(
            Index::create()
                .name("pay_payments_due_check")
                .table(Alias::new("pay_payments"))
                .col(Alias::new("state"))
                .col(Alias::new("next_check_at"))
                .to_owned(),
        )
        .await?;
        s.exec(
            Table::create()
                .table(Alias::new("pay_status_log"))
                .col(id())
                // charge or invoice.
                .col(key_col(Alias::new("subject")).not_null())
                .col(parent("subject_id"))
                .col(key_col(Alias::new("status")).not_null())
                .col(text("comment"))
                // Who moved it: an operator's name, or `gateway:<code>`.
                .col(text("actor"))
                .col(text("created_at"))
                .to_owned(),
        )
        .await?;
        s.exec(
            Index::create()
                .name("pay_status_log_subject")
                .table(Alias::new("pay_status_log"))
                .col(Alias::new("subject"))
                .col(Alias::new("subject_id"))
                .to_owned(),
        )
        .await?;
        // Invoices: an optional layer over charges. An invoice owns one charge;
        // nothing about a charge reads these tables.
        s.exec(
            Table::create()
                .table(Alias::new("pay_invoices"))
                .col(id())
                .col(key_col(Alias::new("number")).not_null().unique_key())
                // The invoice's own public link.
                .col(key_col(Alias::new("hash")).not_null().unique_key())
                // draft, open, paid, refunded or void.
                .col(key_col(Alias::new("status")).not_null().default("open"))
                .col(key_col(Alias::new("currency")).not_null())
                .col(amount("subtotal"))
                .col(amount("tax"))
                .col(amount("total"))
                .col(text("customer_name"))
                .col(key("customer_email"))
                .col(key("customer_country"))
                .col(key("customer_tax_id"))
                // The record invoiced for, as its owner names it.
                .col(key("related_type"))
                .col(key("related_id"))
                // The charge that pays it.
                .col(ColumnDef::new(Alias::new("charge_id")).big_integer().null())
                .col(text("due_at"))
                .col(text("paid_at"))
                .col(text("created_at"))
                .col(text("updated_at"))
                .to_owned(),
        )
        .await?;
        s.exec(
            Index::create()
                .name("pay_invoices_related")
                .table(Alias::new("pay_invoices"))
                .col(Alias::new("related_type"))
                .col(Alias::new("related_id"))
                .to_owned(),
        )
        .await?;
        s.exec(
            Table::create()
                .table(Alias::new("pay_invoice_items"))
                .col(id())
                .col(parent("invoice_id"))
                .col(ColumnDef::new(Alias::new("description")).text().not_null())
                .col(
                    ColumnDef::new(Alias::new("quantity"))
                        .big_integer()
                        .not_null()
                        .default(1),
                )
                .col(amount("unit_amount"))
                .col(amount("total"))
                .col(key("related_type"))
                .col(key("related_id"))
                .col(
                    ColumnDef::new(Alias::new("sort_order"))
                        .integer()
                        .not_null()
                        .default(0),
                )
                .to_owned(),
        )
        .await?;
        s.exec(
            Index::create()
                .name("pay_invoice_items_invoice")
                .table(Alias::new("pay_invoice_items"))
                .col(Alias::new("invoice_id"))
                .to_owned(),
        )
        .await?;
        s.exec(
            Table::create()
                .table(Alias::new("pay_methods"))
                .col(id())
                // The code of a gateway registered at `rainmill.pay.gateway`.
                .col(key_col(Alias::new("gateway")).not_null().unique_key())
                // What the customer reads.
                .col(ColumnDef::new(Alias::new("label")).text().not_null())
                .col(bool_col(Alias::new("enabled")).not_null().default(1))
                .col(
                    ColumnDef::new(Alias::new("sort_order"))
                        .integer()
                        .not_null()
                        .default(0),
                )
                .col(text("created_at"))
                .col(text("updated_at"))
                .to_owned(),
        )
        .await
    }
}
