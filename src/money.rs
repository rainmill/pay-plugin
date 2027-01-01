//! Amounts in minor units: how many decimals a currency has, and an amount
//! written for people and read back from them.

/// How many decimal places `currency` (ISO 4217) has: 0 for JPY, 3 for KWD,
/// 2 for the rest.
pub fn exponent(currency: &str) -> u32 {
    match currency.to_ascii_uppercase().as_str() {
        "BIF" | "CLP" | "DJF" | "GNF" | "ISK" | "JPY" | "KMF" | "KRW" | "PYG" | "RWF" | "UGX"
        | "UYI" | "VND" | "VUV" | "XAF" | "XOF" | "XPF" => 0,
        "BHD" | "IQD" | "JOD" | "KWD" | "LYD" | "OMR" | "TND" => 3,
        _ => 2,
    }
}

/// `minor` in `currency` as people write it, without grouping: `1250` EUR is
/// `12.50`, `1250` JPY is `1250`.
pub fn format(minor: i64, currency: &str) -> String {
    let places = exponent(currency);
    if places == 0 {
        return minor.to_string();
    }
    let scale = 10_i64.pow(places);
    let sign = if minor < 0 { "-" } else { "" };
    let abs = minor.unsigned_abs();
    let scale = scale.unsigned_abs();
    format!(
        "{sign}{}.{:0width$}",
        abs / scale,
        abs % scale,
        width = places as usize
    )
}

/// `minor` in `currency` with its code: `12.50 EUR`.
pub fn display(minor: i64, currency: &str) -> String {
    format!(
        "{} {}",
        format(minor, currency),
        currency.to_ascii_uppercase()
    )
}

/// Reads an amount as people write it (`12.5`, `12.50`, `1,250.00`) in
/// minor units of `currency`. `None` for anything else, or more decimals
/// than the currency has.
pub fn parse(text: &str, currency: &str) -> Option<i64> {
    let places = exponent(currency) as usize;
    let cleaned: String = text
        .trim()
        .chars()
        .filter(|c| *c != ',' && *c != ' ')
        .collect();
    let (negative, digits) = match cleaned.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, cleaned.as_str()),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    if !whole.chars().all(|c| c.is_ascii_digit())
        || !fraction.chars().all(|c| c.is_ascii_digit())
        || fraction.len() > places
    {
        return None;
    }
    let whole: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().ok()?
    };
    let fraction: i64 = if fraction.is_empty() {
        0
    } else {
        format!("{fraction:0<places$}").parse().ok()?
    };
    let value = whole
        .checked_mul(10_i64.pow(places as u32))?
        .checked_add(fraction)?;
    Some(if negative { -value } else { value })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_read_and_write_in_the_currency_s_places() {
        assert_eq!(format(1250, "EUR"), "12.50");
        assert_eq!(format(5, "usd"), "0.05");
        assert_eq!(format(-1250, "EUR"), "-12.50");
        assert_eq!(format(1250, "JPY"), "1250");
        assert_eq!(format(1250, "KWD"), "1.250");
        assert_eq!(display(1250, "eur"), "12.50 EUR");
        assert_eq!(parse("12.5", "EUR"), Some(1250));
        assert_eq!(parse("1,250.00", "EUR"), Some(125_000));
        assert_eq!(parse("12", "EUR"), Some(1200));
        assert_eq!(parse("12.505", "EUR"), None);
        assert_eq!(parse("1250", "JPY"), Some(1250));
        assert_eq!(parse("abc", "EUR"), None);
        assert_eq!(parse("", "EUR"), None);
    }
}
