//! 基础模型：标的、板块分类、买卖方向、日线记录。

use crate::date::Date;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn as_str(&self) -> &'static str {
        match self {
            Side::Buy => "BUY",
            Side::Sell => "SELL",
        }
    }
}

/// 板块（按代码前缀判定，不依赖参考表 board 字段的取值口径）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Board {
    ShMain, // 60xxxx.XSHG
    SzMain, // 00xxxx.XSHE
    Gem,    // 30xxxx.XSHE 创业板
    Star,   // 688/689.XSHG 科创板
    Bse,    // xxxxxx.XBSE 北交所
    Other,  // B 股、存托凭证等
}

impl Board {
    pub fn as_str(&self) -> &'static str {
        match self {
            Board::ShMain => "sh_main",
            Board::SzMain => "sz_main",
            Board::Gem => "gem",
            Board::Star => "star",
            Board::Bse => "bse",
            Board::Other => "other",
        }
    }
}

pub fn classify_board(symbol: &str) -> Board {
    let (code, suf) = match symbol.split_once('.') {
        Some((c, s)) => (c, s),
        None => (symbol, ""),
    };
    match suf {
        "XSHG" => {
            if code.starts_with("60") {
                Board::ShMain
            } else if code.starts_with("688") || code.starts_with("689") {
                Board::Star
            } else {
                Board::Other
            }
        }
        "XSHE" => {
            if code.starts_with("00") {
                Board::SzMain
            } else if code.starts_with("30") {
                Board::Gem
            } else {
                Board::Other
            }
        }
        "XBSE" => Board::Bse,
        _ => Board::Other,
    }
}

pub fn is_main_board(b: Board) -> bool {
    matches!(b, Board::ShMain | Board::SzMain)
}

/// 日线 / 分钟线统一记录（quant_data_v2：stock/1d、stock/1m 同 8 列）。
#[derive(Clone, Debug)]
pub struct Bar {
    pub date: Date,
    pub symbol: String,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64, // 股
    pub amount: f64, // 元
}

/// 涨跌停价（reference/price_limits/<YYYY>.parquet）。
#[derive(Clone, Copy, Debug, Default)]
pub struct Limit {
    pub up: Option<f64>,
    pub down: Option<f64>,
}

/// 指数日线点（index/1d/<code>.parquet）。
#[derive(Clone, Copy, Debug)]
pub struct IndexBar {
    pub date: Date,
    pub close: f64,
}

/// 证券主表条目（reference/securities_master.parquet）。
#[derive(Clone, Debug)]
pub struct SecurityInfo {
    pub symbol: String,
    pub list_date: Option<Date>,
    pub delist_date: Option<Date>,
}
