//! 选股策略：动量、低波动、微盘（最小总市值）。全部为等权目标组合。

use std::cmp::Ordering;
use std::collections::HashSet;

use qcore::{classify_board, is_main_board, Board, Date};

use crate::market::MarketData;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardFilter {
    MainOnly,
    All,
}

impl BoardFilter {
    pub fn allowed(&self, b: Board) -> bool {
        match self {
            BoardFilter::All => true,
            BoardFilter::MainOnly => is_main_board(b),
        }
    }
    pub fn parse(s: &str) -> BoardFilter {
        match s {
            "all" => BoardFilter::All,
            _ => BoardFilter::MainOnly,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            BoardFilter::MainOnly => "main",
            BoardFilter::All => "all",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SelectParams {
    pub top_k: usize,
    pub board: BoardFilter,
    pub min_amount: f64,
    pub min_list_days: i32,
    pub exclude_st: bool,
}

impl Default for SelectParams {
    fn default() -> Self {
        Self {
            top_k: 10,
            board: BoardFilter::MainOnly,
            min_amount: 50_000_000.0,
            min_list_days: 120,
            exclude_st: true,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum StrategyKind {
    /// N 日动量（后复权），取前 top_k。
    Momentum { lookback: usize },
    /// N 日反转（后复权涨得最少），取前 top_k。
    Reversal { lookback: usize },
    /// 过去 lookback 日收益率标准差最小，取前 top_k。
    LowVol { lookback: usize },
    /// 总市值最小，取前 top_k。
    Microcap,
}

impl StrategyKind {
    pub fn name(&self) -> &'static str {
        match self {
            StrategyKind::Momentum { .. } => "momentum",
            StrategyKind::Reversal { .. } => "reversal",
            StrategyKind::LowVol { .. } => "lowvol",
            StrategyKind::Microcap => "microcap",
        }
    }

    pub fn parse(name: &str, lookback: usize) -> Option<StrategyKind> {
        match name {
            "momentum" => Some(StrategyKind::Momentum { lookback }),
            "reversal" => Some(StrategyKind::Reversal { lookback }),
            "lowvol" => Some(StrategyKind::LowVol { lookback }),
            "microcap" => Some(StrategyKind::Microcap),
            _ => None,
        }
    }

    /// 在 date 收盘后按因子打分选股，返回按得分降序排列的 (symbol_id, score) 列表。
    /// 只使用 date 当日及之前的数据（无未来函数）；score 越大越优先。
    pub fn select_scored(&self, md: &MarketData, date: Date, p: &SelectParams) -> Vec<(u32, f64)> {
        self.select_scored_in(md, date, p, None)
    }

    /// 同 [`select_scored`](Self::select_scored)，但可限定股票池：`universe = Some(ids)` 时只在这些
    /// symbol_id 里选股（问财等外部选股池），`None` 等价于 `select_scored`。
    pub fn select_scored_in(
        &self,
        md: &MarketData,
        date: Date,
        p: &SelectParams,
        universe: Option<&HashSet<u32>>,
    ) -> Vec<(u32, f64)> {
        let empty: Vec<u32> = Vec::new();
        let ids = md.day_symbols.get(&date).unwrap_or(&empty);
        let mut cands: Vec<(u32, f64)> = Vec::new();
        for &id in ids {
            if let Some(u) = universe {
                if !u.contains(&id) {
                    continue;
                }
            }
            let Some(s) = md.series.get(id as usize).and_then(|x| x.as_ref()) else {
                continue;
            };
            let sym = &md.symbols[id as usize];
            if !p.board.allowed(classify_board(sym)) {
                continue;
            }
            if p.exclude_st && md.is_st(id, date) {
                continue;
            }
            if let Some(ld) = md.list_dates.get(&id) {
                if date - *ld < p.min_list_days {
                    continue;
                }
            }
            let Some(amt) = s.avg_amount(date, 20) else {
                continue;
            };
            if amt < p.min_amount {
                continue;
            }
            match self {
                StrategyKind::Momentum { lookback } => {
                    if let Some(r) = md.hfq_ret(id, date, *lookback) {
                        if r.is_finite() {
                            cands.push((id, r));
                        }
                    }
                }
                StrategyKind::Reversal { lookback } => {
                    if let Some(r) = md.hfq_ret(id, date, *lookback) {
                        if r.is_finite() {
                            cands.push((id, -r));
                        }
                    }
                }
                StrategyKind::LowVol { lookback } => {
                    if let Some(v) = s.vol(date, *lookback) {
                        if v.is_finite() && v > 0.0 {
                            cands.push((id, -v));
                        }
                    }
                }
                StrategyKind::Microcap => {
                    if let Some(mv) = md.mv.get(&(id, date)) {
                        if mv.is_finite() && *mv > 0.0 {
                            cands.push((id, -*mv));
                        }
                    }
                }
            }
        }
        // 分数降序；并列按代码升序，保证确定性
        cands.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(Ordering::Equal)
                .then_with(|| md.symbols[a.0 as usize].cmp(&md.symbols[b.0 as usize]))
        });
        cands.truncate(p.top_k);
        cands
    }

    /// 在 date 收盘后选股，返回 (symbol_id, weight) 等权列表。
    pub fn select(&self, md: &MarketData, date: Date, p: &SelectParams) -> Vec<(u32, f64)> {
        let cands = self.select_scored(md, date, p);
        if cands.is_empty() {
            return Vec::new();
        }
        let w = 1.0 / cands.len() as f64;
        cands.into_iter().map(|(id, _)| (id, w)).collect()
    }

    /// 同 [`select`](Self::select)，但可限定股票池：`universe = Some(ids)` 时只在这些
    /// symbol_id 里选股（问财等外部选股池），`None` 等价于 `select`。
    pub fn select_in(
        &self,
        md: &MarketData,
        date: Date,
        p: &SelectParams,
        universe: Option<&HashSet<u32>>,
    ) -> Vec<(u32, f64)> {
        let cands = self.select_scored_in(md, date, p, universe);
        if cands.is_empty() {
            return Vec::new();
        }
        let w = 1.0 / cands.len() as f64;
        cands.into_iter().map(|(id, _)| (id, w)).collect()
    }
}

/// 把 6 位代码（问财/同花顺口径，如 `600519`、`300750`）补成行情库的 symbol 格式
/// （`600519.XSHG`、`300750.XSHE`）；已带后缀的原样返回。无法判定时返回 `None`。
pub fn to_store_symbol(code: &str) -> Option<String> {
    let c = code.trim();
    if c.is_empty() {
        return None;
    }
    if c.contains('.') {
        return Some(c.to_ascii_uppercase());
    }
    let digits: String = c.chars().filter(|ch| ch.is_ascii_digit()).collect();
    if digits.len() != 6 {
        return None;
    }
    let suffix = match digits.as_bytes()[0] {
        b'6' | b'9' => "XSHG",
        b'0' | b'2' | b'3' => "XSHE",
        b'4' | b'8' => "XBSE",
        _ => return None,
    };
    Some(format!("{digits}.{suffix}"))
}

/// 把代码列表解析为行情库里的 symbol_id 集合（找不到的代码忽略）。
pub fn universe_ids(md: &MarketData, codes: &[String]) -> HashSet<u32> {
    let mut out = HashSet::new();
    for c in codes {
        if let Some(id) = md.id_of(c.trim()) {
            out.insert(id);
            continue;
        }
        if let Some(sym) = to_store_symbol(c) {
            if let Some(id) = md.id_of(&sym) {
                out.insert(id);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::to_store_symbol;

    #[test]
    fn store_symbol_mapping() {
        assert_eq!(to_store_symbol("600519").as_deref(), Some("600519.XSHG"));
        assert_eq!(to_store_symbol("688981").as_deref(), Some("688981.XSHG"));
        assert_eq!(to_store_symbol("000001").as_deref(), Some("000001.XSHE"));
        assert_eq!(to_store_symbol("300750").as_deref(), Some("300750.XSHE"));
        assert_eq!(to_store_symbol("430047").as_deref(), Some("430047.XBSE"));
        assert_eq!(to_store_symbol("600519.xshg").as_deref(), Some("600519.XSHG"));
        assert_eq!(to_store_symbol("ABC"), None);
        assert_eq!(to_store_symbol("12345"), None);
    }
}
