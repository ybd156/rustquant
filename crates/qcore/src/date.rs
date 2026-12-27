//! 公历日期层：Date = 自 1970-01-01 起的天数（civil days，UTC 日期轴）。
//! 与行情数据约定一致：日线 ts 为当日 00:00 UTC 毫秒，除以 86_400_000 即得 Date。

pub type Date = i32;

/// Howard Hinnant 的 days_from_civil：年/月/日 -> 自 1970-01-01 的天数。
pub fn days_from_civil(y: i32, m: u32, d: u32) -> Date {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u32; // [0, 399]
    let mp = (m + 9) % 12; // March = 0
    let doy = (153 * mp + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146097 + doe as i32 - 719468
}

/// civil_from_days：自 1970-01-01 的天数 -> (年, 月, 日)。
pub fn civil_from_days(z: Date) -> (i32, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u32; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe as i32 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 解析 "YYYY-MM-DD"。
pub fn parse_date(s: &str) -> Option<Date> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i32 = s[0..4].parse().ok()?;
    let m: u32 = s[5..7].parse().ok()?;
    let d: u32 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

/// 格式化为 "YYYY-MM-DD"。
pub fn format_date(d: Date) -> String {
    let (y, m, dd) = civil_from_days(d);
    format!("{:04}-{:02}-{:02}", y, m, dd)
}

/// 毫秒时间戳 -> Date（按 UTC 日期轴，日线 ts 即当日 00:00 UTC）。
pub fn ts_to_date(ts_ms: i64) -> Date {
    ts_ms.div_euclid(86_400_000) as Date
}

/// 0 = 周一 ... 6 = 周日。
pub fn weekday(d: Date) -> u32 {
    (d + 3).rem_euclid(7) as u32
}

pub fn year_of(d: Date) -> i32 {
    civil_from_days(d).0
}

pub fn is_weekend(d: Date) -> bool {
    weekday(d) >= 5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let d = days_from_civil(2026, 12, 25);
        assert_eq!(civil_from_days(d), (2026, 12, 25));
        assert_eq!(parse_date("2026-12-25"), Some(d));
        assert_eq!(format_date(d), "2026-12-25");
    }

    #[test]
    fn epoch_and_weekday() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(weekday(0), 3); // 1970-01-01 周四
        assert_eq!(weekday(days_from_civil(2026, 12, 25)), 4); // 周五
    }
}
