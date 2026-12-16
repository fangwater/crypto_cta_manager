//! Domestic futures sectors for NAV curves (2026-12-16 table). A contract
//! belongs to its product's sector, and a commodity also to 全商品; index and
//! bond futures are not commodities. Products outside the table are 其他.

pub const ALL_COMMODITIES: &str = "全商品";
pub const OTHER: &str = "其他";

const SECTORS: [(&str, bool, &[&str]); 9] = [
    (
        "化工",
        true,
        &[
            "TA", "PX", "PR", "EG", "PF", "MA", "L", "PP", "V", "PG", "PL",
        ],
    ),
    (
        "黑色",
        true,
        &["RB", "HC", "J", "JM", "FG", "SA", "AO", "SH", "SF", "SM"],
    ),
    (
        "有色",
        true,
        &["CU", "BC", "AL", "AD", "ZN", "NI", "SN", "SS", "PT"],
    ),
    ("油脂", true, &["A", "B", "M", "Y", "OI", "RM"]),
    ("贵金属", true, &["AU", "AG", "PD"]),
    ("橡胶", true, &["RU", "NR", "BR"]),
    ("硅", true, &["LC", "PS", "SI"]),
    ("股指", false, &["IF", "IH", "IC", "IM"]),
    ("国债", false, &["T", "TF", "TL", "TS"]),
];

/// Every curve name in display order.
pub fn names() -> impl Iterator<Item = &'static str> {
    SECTORS
        .iter()
        .map(|(name, _, _)| *name)
        .chain([ALL_COMMODITIES, OTHER])
}

/// The product code of a contract such as `rb2701`, `SA701` or `IF2703`.
fn product(symbol: &str) -> String {
    symbol
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect::<String>()
        .to_ascii_uppercase()
}

/// The curves a contract adds to: its sector, and 全商品 for a commodity.
pub fn of(symbol: &str) -> Vec<&'static str> {
    let product = product(symbol);
    match SECTORS
        .iter()
        .find(|(_, _, products)| products.contains(&product.as_str()))
    {
        Some((name, true, _)) => vec![name, ALL_COMMODITIES],
        Some((name, false, _)) => vec![name],
        None => vec![OTHER],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contracts_map_to_their_sector_and_commodities() {
        assert_eq!(of("rb2701"), ["黑色", ALL_COMMODITIES]);
        assert_eq!(of("SA701"), ["黑色", ALL_COMMODITIES]);
        assert_eq!(of("j2701"), ["黑色", ALL_COMMODITIES]);
        assert_eq!(of("l2705"), ["化工", ALL_COMMODITIES]);
        assert_eq!(of("lc2705"), ["硅", ALL_COMMODITIES]);
        assert_eq!(of("IF2703"), ["股指"]);
        assert_eq!(of("TL2703"), ["国债"]);
        assert_eq!(of("sc2702"), [OTHER]);
        let commodities: usize = SECTORS
            .iter()
            .filter(|(_, commodity, _)| *commodity)
            .map(|(_, _, products)| products.len())
            .sum();
        assert_eq!(commodities, 45);
        assert_eq!(names().count(), 11);
    }
}
