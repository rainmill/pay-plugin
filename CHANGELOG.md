# Changelog

Notable changes to `rainmill-pay`. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[Semantic Versioning](https://semver.org/) as Cargo reads it: before 1.0 a minor
bump is breaking and a patch is additive.

## [Unreleased]

### Added

- First release, 0.1.0. Charges any plugin can take payment for, gateways plugged in at `rainmill.pay.gateway`, webhooks and a reconcile job as the source of truth, and events on paid, refunded and failed.
- Optional invoices over charges, the `rainmill.pay.charge` and `rainmill.pay.invoice` components, and admin screens for charges, invoices and payment methods.
- Invoices turn on and off with the feature switch `rainmill.pay.invoices` in Settings > Features.
