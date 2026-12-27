//! 北京时间（UTC+8，无夏令时）工具：时间戳换算、解析与 A 股交易时段判断。
//!
//! 不依赖 chrono，使用 Howard Hinnant 的 `civil_from_days` / `days_from_civil` 算法
//! （已用 Node `Date` 对照验证，见 `#[cfg(test)]`）。

use anyhow::{anyhow, Result};

pub const BEIJING_OFFSET_SECS: i64 = 8 * 3600;

/// 当前 Unix 秒。
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Unix 秒 → 北京时间的 (年, 月, 日, 时, 分, 秒)。
pub fn beijing_parts(ts: i64) -> (i64, u32, u32, u32, u32, u32) {
    let local = ts + BEIJING_OFFSET_SECS;
    let days = local.div_euclid(86400);
    let secs = local.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    let hh = (secs / 3600) as u32;
    let mi = ((secs % 3600) / 60) as u32;
    let ss = (secs % 60) as u32;
    (y, m as u32, d as u32, hh, mi, ss)
}

/// Unix 秒 → "YYYY-MM-DD HH:MM:SS"（北京时间）。
pub fn format_beijing(ts: i64) -> String {
    let (y, m, d, hh, mi, ss) = beijing_parts(ts);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mi:02}:{ss:02}")
}

/// 北京时间 → Unix 秒。
pub fn unix_from_beijing(y: i64, m: u32, d: u32, hh: u32, mi: u32, ss: u32) -> i64 {
    let days = days_from_civil(y, m as i64, d as i64);
    days * 86400 + hh as i64 * 3600 + mi as i64 * 60 + ss as i64 - BEIJING_OFFSET_SECS
}

/// 星期：0=周日, 1=周一, ..., 6=周六（按北京时间日期，而非 UTC 日期）。
pub fn weekday(ts: i64) -> u32 {
    let days = (ts + BEIJING_OFFSET_SECS).div_euclid(86400);
    (days + 4).rem_euclid(7) as u32
}

pub fn weekday_name(ts: i64) -> &'static str {
    const NAMES: [&str; 7] = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];
    NAMES[weekday(ts) as usize]
}

fn valid_ymd(y: i64, mo: u32, d: u32) -> bool {
    (1970..=2200).contains(&y) && (1..=12).contains(&mo) && (1..=31).contains(&d)
}

/// 解析 "YYYY-MM-DD HH:MM:SS"（也接受 `/` 分隔、`T` 分隔、缺秒、只有日期），按北京时间。
pub fn parse_beijing_datetime(s: &str) -> Option<i64> {
    let s = s.trim().replace('/', "-").replace('T', " ");
    let mut parts = s.split_whitespace();
    let date = parts.next()?;
    let time = parts.next();
    let mut dp = date.split('-');
    let y: i64 = dp.next()?.parse().ok()?;
    let mo: u32 = dp.next()?.parse().ok()?;
    let d: u32 = dp.next()?.parse().ok()?;
    if dp.next().is_some() || !valid_ymd(y, mo, d) {
        return None;
    }
    let (hh, mi, ss) = match time {
        Some(t) => {
            let mut tp = t.split(':');
            let hh: u32 = tp.next()?.parse().ok()?;
            let mi: u32 = tp.next().unwrap_or("0").parse().ok()?;
            let ss: u32 = tp.next().unwrap_or("0").parse().ok()?;
            (hh, mi, ss)
        }
        None => (0, 0, 0),
    };
    if hh > 23 || mi > 59 || ss > 60 {
        return None;
    }
    Some(unix_from_beijing(y, mo, d, hh, mi, ss))
}

/// 解析腾讯行情时间戳 "YYYYMMDDHHMMSS"（北京时间）。
pub fn parse_compact_beijing(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() != 14 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let mo: u32 = s[4..6].parse().ok()?;
    let d: u32 = s[6..8].parse().ok()?;
    let hh: u32 = s[8..10].parse().ok()?;
    let mi: u32 = s[10..12].parse().ok()?;
    let ss: u32 = s[12..14].parse().ok()?;
    if !valid_ymd(y, mo, d) || hh > 23 || mi > 59 || ss > 60 {
        return None;
    }
    Some(unix_from_beijing(y, mo, d, hh, mi, ss))
}

/// 2026 年 A 股法定休市日（周一至周五中的休市日；静态清单，每年需更新）。
/// 法定节假日安排：元旦 1/1-1/3、春节 2/15-2/23、清明 4/4-4/6、劳动节 5/1-5/5、
/// 端午 6/19-6/21、中秋 9/25-9/27、国庆 10/1-10/7。
const CN_HOLIDAYS_2026: &[(u32, u32)] = &[
    (1, 1),
    (1, 2),
    (2, 16),
    (2, 17),
    (2, 18),
    (2, 19),
    (2, 20),
    (2, 23),
    (4, 6),
    (5, 1),
    (5, 4),
    (5, 5),
    (6, 19),
    (9, 25),
    (10, 1),
    (10, 2),
    (10, 5),
    (10, 6),
    (10, 7),
];

pub fn is_a_share_holiday(ts: i64) -> bool {
    let (y, mo, d, _, _, _) = beijing_parts(ts);
    y == 2026 && CN_HOLIDAYS_2026.contains(&(mo, d))
}

/// 是否交易日（周一至周五且不在休市日清单中）。
pub fn is_trading_day(ts: i64) -> bool {
    let wd = weekday(ts);
    (1..=5).contains(&wd) && !is_a_share_holiday(ts)
}

/// 是否 A 股交易时段：工作日 09:15–15:05（北京时间，含两端；覆盖集合竞价到收盘后 5 分钟）。
/// 未处理临时休市；实时性以行情自带时间戳 `is_quote_fresh` 为准。
pub fn is_trading_session(ts: i64) -> bool {
    if !is_trading_day(ts) {
        return false;
    }
    let (_, _, _, hh, mi, ss) = beijing_parts(ts);
    let secs = hh * 3600 + mi * 60 + ss;
    (9 * 3600 + 15 * 60..=15 * 3600 + 5 * 60).contains(&secs)
}

/// 当前所处时段描述（用于日志/UI 展示）。
pub fn market_session(ts: i64) -> &'static str {
    let wd = weekday(ts);
    if wd == 0 || wd == 6 {
        return "weekend";
    }
    if is_a_share_holiday(ts) {
        return "holiday";
    }
    let (_, _, _, hh, mi, ss) = beijing_parts(ts);
    let minutes = hh * 60 + mi;
    let secs = hh * 3600 + mi * 60 + ss;
    if minutes < 9 * 60 + 15 {
        "pre_open"
    } else if minutes <= 11 * 60 + 30 {
        "morning"
    } else if minutes < 13 * 60 {
        "lunch_break"
    } else if secs <= 15 * 3600 + 5 * 60 {
        "afternoon"
    } else {
        "closed"
    }
}

/// 行情是否新鲜：行情自带时间戳距今不超过 `max_age_secs`（非交易时段返回 false）。
pub fn is_quote_fresh(quote_ts: i64, now: i64, max_age_secs: i64) -> bool {
    is_trading_session(now) && now - quote_ts <= max_age_secs && quote_ts <= now + 60
}

/// 校验北京时间三元组（测试/调用方辅助）。
pub fn ensure_valid_ymd(y: i64, mo: u32, d: u32) -> Result<()> {
    if valid_ymd(y, mo, d) {
        Ok(())
    } else {
        Err(anyhow!("非法日期: {y}-{mo}-{d}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_conversion_matches_reference() {
        assert_eq!(format_beijing(0), "1970-01-01 08:00:00");
        assert_eq!(unix_from_beijing(2026, 12, 25, 15, 0, 0), 1798182000);
        assert_eq!(format_beijing(1798182000), "2026-12-25 15:00:00");
        assert_eq!(unix_from_beijing(2026, 12, 28, 0, 0, 0), 1798387200);
        assert_eq!(format_beijing(1798420500), "2026-12-28 09:15:00");
        assert_eq!(format_beijing(1798441500), "2026-12-28 15:05:00");
    }

    #[test]
    fn weekday_and_parsers() {
        assert_eq!(weekday(0), 4); // 1970-01-01 周四
        assert_eq!(weekday_name(0), "周四");
        assert_eq!(weekday(1798420500), 1); // 2026-12-28 周一
        // 北京时间周一 00:30（UTC 仍为周日）→ 星期按北京时间算周一
        assert_eq!(weekday(unix_from_beijing(2026, 12, 28, 0, 30, 0)), 1);
        assert_eq!(parse_beijing_datetime("2026-12-25 15:00:00"), Some(1798182000));
        assert_eq!(parse_beijing_datetime("2026/12/25 15:00"), Some(1798182000));
        assert_eq!(parse_beijing_datetime("2026-12-25"), Some(unix_from_beijing(2026, 12, 25, 0, 0, 0)));
        assert_eq!(parse_beijing_datetime("bad"), None);
        assert_eq!(parse_beijing_datetime("2026-13-01 00:00:00"), None);
        // 腾讯 20261225161409 = 2026-12-25 16:14:09
        assert_eq!(parse_compact_beijing("20261225161409"), Some(1798186449));
        assert_eq!(parse_compact_beijing("2026122516140"), None);
        assert_eq!(parse_compact_beijing("abcdefghijklmn"), None);
    }

    #[test]
    fn trading_session_boundaries() {
        // 2026-12-28 周一
        assert!(!is_trading_session(1798420499)); // 09:14:59
        assert!(is_trading_session(1798420500)); // 09:15:00
        assert!(is_trading_session(1798420500 + 3600)); // 10:15
        assert!(is_trading_session(1798441500)); // 15:05:00
        assert!(!is_trading_session(1798441501)); // 15:05:01
        assert!(!is_trading_session(1798387200)); // 00:00:00
        assert!(!is_trading_session(1798336800)); // 2026-12-27 周日 10:00
        assert!(!is_trading_session(unix_from_beijing(2026, 10, 1, 10, 0, 0))); // 国庆休市
        assert!(is_trading_session(unix_from_beijing(2026, 12, 25, 10, 0, 0))); // 周五
        assert_eq!(market_session(unix_from_beijing(2026, 12, 28, 10, 0, 0)), "morning");
        assert_eq!(market_session(unix_from_beijing(2026, 12, 28, 12, 0, 0)), "lunch_break");
        assert_eq!(market_session(unix_from_beijing(2026, 12, 28, 14, 0, 0)), "afternoon");
        assert_eq!(market_session(unix_from_beijing(2026, 12, 28, 16, 0, 0)), "closed");
        assert_eq!(market_session(unix_from_beijing(2026, 12, 27, 10, 0, 0)), "weekend");
        assert_eq!(market_session(unix_from_beijing(2026, 12, 28, 0, 30, 0)), "pre_open");
    }

    #[test]
    fn quote_freshness() {
        let now = unix_from_beijing(2026, 12, 28, 10, 0, 0);
        assert!(is_quote_fresh(now - 10, now, 60));
        assert!(!is_quote_fresh(now - 120, now, 60));
        assert!(!is_quote_fresh(now - 10, unix_from_beijing(2026, 12, 28, 16, 0, 0), 60)); // 收盘后不判定新鲜
    }
}
