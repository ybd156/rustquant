//! 政策/官方资讯的规则分类、标签、关联股票、情绪与重要度打分。
//!
//! 纯函数、无网络、无外部依赖：全部基于内置关键词词典与规则，
//! 单元测试用固定文本即可覆盖，不依赖任何在线接口。
//!
//! - [`classify_category`]：政策 / 宏观 / 行业 / 公司 / 市场 / 其他 六分类（标题权重 3、正文权重 1）。
//! - [`extract_tags`]：主题标签（最多 5 个，按命中分排序）。
//! - [`match_stocks`]：关联股票（内置常用 A 股简称词典 + 正文 6 位代码扫描，输出归一化代码）。
//! - [`score_sentiment`]：情绪打分（-1..1，利好/中性/利空，带简单否定词翻转）。
//! - [`score_importance`]：重要度 0..100（来源权重 + 分类 + 高影响关键词）。
//! - [`classify_item`]：一次性给出 [`Classification`]。

/// 资讯分类。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Category {
    /// 政策法规（国务院 / 部委 / 监管机构）。
    Policy,
    /// 宏观（货币 / 财政 / 经济数据）。
    Macro,
    /// 行业产业。
    Industry,
    /// 公司公告与个股。
    Company,
    /// 市场快讯与行情。
    Market,
    /// 其他。
    Other,
}

impl Category {
    /// 中文名（入库/展示用）。
    pub fn name(self) -> &'static str {
        match self {
            Category::Policy => "政策",
            Category::Macro => "宏观",
            Category::Industry => "行业",
            Category::Company => "公司",
            Category::Market => "市场",
            Category::Other => "其他",
        }
    }

    /// 解析中文名或英文 key（大小写不敏感）。
    pub fn parse(s: &str) -> Option<Category> {
        match s.trim() {
            "政策" | "policy" | "Policy" | "POLICY" => Some(Category::Policy),
            "宏观" | "macro" | "Macro" | "MACRO" => Some(Category::Macro),
            "行业" | "industry" | "Industry" | "INDUSTRY" => Some(Category::Industry),
            "公司" | "company" | "Company" | "COMPANY" => Some(Category::Company),
            "市场" | "market" | "Market" | "MARKET" => Some(Category::Market),
            "其他" | "other" | "Other" | "OTHER" => Some(Category::Other),
            _ => None,
        }
    }
}

/// 全部分类（展示顺序）。
pub const CATEGORIES: &[Category] = &[
    Category::Policy,
    Category::Macro,
    Category::Industry,
    Category::Company,
    Category::Market,
    Category::Other,
];

/// 标签最多保留个数。
pub const MAX_TAGS: usize = 5;

/// 一次分类的全部结果。
#[derive(Clone, Debug, PartialEq)]
pub struct Classification {
    /// 分类。
    pub category: Category,
    /// 主题标签（最多 [`MAX_TAGS`] 个）。
    pub tags: Vec<String>,
    /// 关联股票（归一化代码，如 `600519.SH`）。
    pub stocks: Vec<String>,
    /// 情绪分（-1..1，正=利好）。
    pub sentiment: f64,
    /// 情绪标签：`利好` / `中性` / `利空`。
    pub sentiment_label: String,
    /// 重要度 0..100。
    pub importance: u8,
}

// ---------------------------------------------------------------------------
// 关键词命中计数
// ---------------------------------------------------------------------------

/// 关键词命中次数：ASCII 关键词要求两侧不是 ASCII 字母/数字（避免 `AI` 命中 `CAIRO` 之类）。
fn count_keyword(text: &str, kw: &str) -> usize {
    if kw.is_empty() || text.is_empty() {
        return 0;
    }
    if kw.is_ascii() {
        let hay = text.as_bytes();
        let needle = kw.as_bytes();
        let n = needle.len();
        let mut count = 0usize;
        let mut i = 0usize;
        while i + n <= hay.len() {
            if &hay[i..i + n] == needle {
                let before_ok = i == 0 || !hay[i - 1].is_ascii_alphanumeric();
                let after = i + n;
                let after_ok = after == hay.len() || !hay[after].is_ascii_alphanumeric();
                if before_ok && after_ok {
                    count += 1;
                    i += n;
                    continue;
                }
            }
            i += 1;
        }
        count
    } else {
        text.matches(kw).count()
    }
}

fn dict_score(title: &str, content: &str, words: &[&str]) -> usize {
    let mut score = 0usize;
    for &w in words {
        score += count_keyword(title, w) * 3 + count_keyword(content, w);
    }
    score
}

// ---------------------------------------------------------------------------
// 分类词典
// ---------------------------------------------------------------------------

const POLICY_WORDS: &[&str] = &[
    "国务院",
    "中共中央",
    "中央办公厅",
    "国办",
    "中办",
    "央行",
    "人民银行",
    "证监会",
    "金融监管总局",
    "银保监会",
    "保监会",
    "发改委",
    "发展改革委",
    "财政部",
    "工信部",
    "工业和信息化部",
    "商务部",
    "住建部",
    "住房城乡建设部",
    "自然资源部",
    "生态环境部",
    "交通运输部",
    "农业农村部",
    "卫健委",
    "教育部",
    "科技部",
    "外汇局",
    "税务总局",
    "海关总署",
    "国资委",
    "市场监管总局",
    "国家网信办",
    "国常会",
    "国务院常务会议",
    "政治局会议",
    "中央政治局",
    "中央经济工作会议",
    "中央财办",
    "印发",
    "通知",
    "意见",
    "办法",
    "条例",
    "规定",
    "规划",
    "实施方案",
    "试点",
    "征求意见",
    "部令",
    "政策",
    "举措",
    "法律",
    "修订",
    "草案",
    "审议通过",
    "审议",
    "部署",
    "批复",
    "决定",
    "公告",
    "细则",
    "指引",
    "指南",
    "标准",
    "若干措施",
    "监管",
    "出台",
    "施行",
    "实施",
    "存款准备金率",
];

const MACRO_WORDS: &[&str] = &[
    "GDP",
    "国内生产总值",
    "CPI",
    "PPI",
    "PMI",
    "社融",
    "社会融资",
    "信贷",
    "M2",
    "M1",
    "进出口",
    "外贸",
    "出口",
    "进口",
    "外汇储备",
    "汇率",
    "人民币汇率",
    "利率",
    "降准",
    "降息",
    "加息",
    "LPR",
    "MLF",
    "逆回购",
    "公开市场操作",
    "国债",
    "专项债",
    "地方债",
    "化债",
    "财政",
    "赤字",
    "预算",
    "减税",
    "降费",
    "通胀",
    "通缩",
    "就业",
    "失业率",
    "工业增加值",
    "固定资产投资",
    "社会消费品零售",
    "社零",
    "经济运行",
    "经济增长",
    "货币政策",
    "财政政策",
    "宏观",
    "流动性",
    "再贷款",
    "再贴现",
    "存款准备金",
    "统计局",
    "利润总额",
];

const INDUSTRY_WORDS: &[&str] = &[
    "行业",
    "产业",
    "产业链",
    "板块",
    "半导体",
    "芯片",
    "集成电路",
    "光伏",
    "风电",
    "储能",
    "锂电",
    "锂电池",
    "氢能",
    "新能源汽车",
    "电动车",
    "智能驾驶",
    "汽车",
    "医药",
    "创新药",
    "医疗器械",
    "疫苗",
    "生物医药",
    "集采",
    "医保",
    "军工",
    "国防",
    "航天",
    "航空",
    "卫星",
    "低空经济",
    "房地产",
    "楼市",
    "银行",
    "保险",
    "证券",
    "券商",
    "白酒",
    "食品饮料",
    "消费电子",
    "家电",
    "钢铁",
    "煤炭",
    "有色",
    "化工",
    "石油",
    "天然气",
    "电力",
    "核电",
    "农业",
    "种业",
    "养殖",
    "生猪",
    "物流",
    "航运",
    "港口",
    "机场",
    "旅游",
    "酒店",
    "传媒",
    "游戏",
    "互联网",
    "通信",
    "5G",
    "算力",
    "数据中心",
    "人工智能",
    "大模型",
    "机器人",
    "量子",
    "数据要素",
    "信创",
    "国产替代",
    "稀土",
    "黄金",
    "成品油",
    "油价",
];

const COMPANY_WORDS: &[&str] = &[
    "股份有限公司",
    "有限公司",
    "公司公告",
    "公告",
    "年报",
    "半年报",
    "季报",
    "业绩预告",
    "业绩快报",
    "预增",
    "预减",
    "预亏",
    "扭亏",
    "回购",
    "增持",
    "减持",
    "股权激励",
    "员工持股",
    "重大合同",
    "中标",
    "签订",
    "停牌",
    "复牌",
    "股东大会",
    "董事会",
    "监事会",
    "高管",
    "董事长",
    "总经理",
    "董秘",
    "分红",
    "派息",
    "权益分派",
    "定增",
    "定向增发",
    "可转债",
    "配股",
    "IPO",
    "上市",
    "退市",
    "问询函",
    "关注函",
    "监管函",
    "澄清",
    "重组",
    "收购",
    "并购",
    "股权转让",
    "实际控制人",
    "控股股东",
    "对外投资",
    "担保",
    "质押",
    "解禁",
    "限售股",
    "立案",
    "行政处罚",
];

const MARKET_WORDS: &[&str] = &[
    "涨停",
    "跌停",
    "涨幅",
    "跌幅",
    "收评",
    "午评",
    "早评",
    "开盘",
    "收盘",
    "沪指",
    "深成指",
    "创业板指",
    "科创50",
    "北证50",
    "上证指数",
    "北向资金",
    "南向资金",
    "主力资金",
    "成交额",
    "换手率",
    "ETF",
    "基金",
    "大盘",
    "个股",
    "异动",
    "龙虎榜",
    "融资融券",
    "打新",
    "指数",
    "行情",
    "拉升",
    "跳水",
];

/// 规则分类：对五类词典分别计分（标题命中 ×3 + 正文命中），取最高分；
/// 同分时按 政策 → 宏观 → 行业 → 公司 → 市场 的优先级；全 0 归为 [`Category::Other`]。
pub fn classify_category(title: &str, content: &str) -> Category {
    let scores: [(Category, usize); 5] = [
        (Category::Policy, dict_score(title, content, POLICY_WORDS)),
        (Category::Macro, dict_score(title, content, MACRO_WORDS)),
        (Category::Industry, dict_score(title, content, INDUSTRY_WORDS)),
        (Category::Company, dict_score(title, content, COMPANY_WORDS)),
        (Category::Market, dict_score(title, content, MARKET_WORDS)),
    ];
    let mut best = (Category::Other, 0usize);
    for (cat, s) in scores {
        if s > best.1 {
            best = (cat, s);
        }
    }
    best.0
}

// ---------------------------------------------------------------------------
// 主题标签
// ---------------------------------------------------------------------------

const TAG_RULES: &[(&str, &[&str])] = &[
    (
        "货币政策",
        &[
            "降准",
            "降息",
            "加息",
            "LPR",
            "MLF",
            "逆回购",
            "货币政策",
            "流动性",
            "公开市场操作",
            "再贷款",
            "再贴现",
            "存款准备金",
            "利率",
        ],
    ),
    (
        "财政政策",
        &[
            "财政",
            "专项债",
            "赤字",
            "减税",
            "降费",
            "国债",
            "转移支付",
            "预算",
            "化债",
            "特别国债",
            "地方债",
        ],
    ),
    (
        "资本市场监管",
        &[
            "证监会",
            "IPO",
            "注册制",
            "退市",
            "减持",
            "分红",
            "信息披露",
            "内幕交易",
            "操纵市场",
            "并购重组",
            "市值管理",
            "中长期资金",
        ],
    ),
    (
        "房地产",
        &[
            "房地产",
            "楼市",
            "房企",
            "住房",
            "公积金",
            "房贷",
            "保障房",
            "城中村",
            "土地出让",
        ],
    ),
    (
        "半导体",
        &[
            "半导体",
            "芯片",
            "集成电路",
            "晶圆",
            "光刻",
            "封测",
            "存储芯片",
            "EDA",
        ],
    ),
    (
        "人工智能",
        &[
            "人工智能",
            "AI",
            "大模型",
            "算力",
            "智算",
            "生成式",
            "智能体",
            "GPU",
            "数据中心",
        ],
    ),
    (
        "新能源",
        &[
            "新能源",
            "新能源汽车",
            "光伏",
            "风电",
            "储能",
            "锂电",
            "锂电池",
            "氢能",
            "充电桩",
            "电网",
            "碳中和",
        ],
    ),
    (
        "汽车",
        &[
            "汽车",
            "新能源汽车",
            "电动车",
            "智能驾驶",
            "自动驾驶",
            "整车",
            "以旧换新",
        ],
    ),
    (
        "医药",
        &[
            "医药",
            "创新药",
            "医疗器械",
            "疫苗",
            "生物医药",
            "集采",
            "医保",
            "CXO",
        ],
    ),
    (
        "军工航天",
        &[
            "军工",
            "国防",
            "航天",
            "航空",
            "导弹",
            "卫星",
            "低空经济",
            "商业航天",
        ],
    ),
    (
        "消费",
        &[
            "消费",
            "内需",
            "文旅",
            "旅游",
            "免税",
            "餐饮",
            "家电",
            "食品饮料",
            "白酒",
        ],
    ),
    (
        "金融",
        &[
            "银行",
            "保险",
            "证券",
            "券商",
            "基金",
            "理财",
            "信托",
            "资本市场",
        ],
    ),
    (
        "外贸",
        &[
            "进出口",
            "外贸",
            "出口",
            "进口",
            "关税",
            "跨境电商",
            "贸易",
            "一带一路",
            "自贸",
        ],
    ),
    (
        "国企改革",
        &["国企改革", "央企", "国资", "混改", "国企"],
    ),
    (
        "数据要素",
        &["数据要素", "数据资产", "数字经济", "数据安全", "隐私计算"],
    ),
    (
        "农业",
        &["农业", "粮食", "种业", "生猪", "养殖", "乡村振兴"],
    ),
    (
        "能源",
        &[
            "煤炭",
            "石油",
            "天然气",
            "原油",
            "成品油",
            "油价",
            "电力",
            "核电",
            "能源",
        ],
    ),
    (
        "基建",
        &[
            "基建",
            "基础设施",
            "城投",
            "水利",
            "铁路",
            "公路",
            "REITs",
        ],
    ),
    (
        "科技创新",
        &[
            "科技",
            "创新",
            "研发",
            "专精特新",
            "国产替代",
            "信创",
            "自主可控",
        ],
    ),
    (
        "绿色环保",
        &["环保", "碳达峰", "绿色", "节能", "减排", "生态"],
    ),
    (
        "区域发展",
        &[
            "自贸区",
            "粤港澳",
            "长三角",
            "京津冀",
            "雄安",
            "海南",
            "西部",
            "东北",
            "成渝",
        ],
    ),
];

/// 主题标签：对每条规则计分（标题命中 ×3 + 正文命中），保留命中分最高的前 [`MAX_TAGS`] 个。
pub fn extract_tags(title: &str, content: &str) -> Vec<String> {
    let mut scored: Vec<(usize, usize, &'static str)> = Vec::new();
    for (idx, &(tag, words)) in TAG_RULES.iter().enumerate() {
        let s = dict_score(title, content, words);
        if s > 0 {
            scored.push((s, idx, tag));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(MAX_TAGS)
        .map(|(_, _, tag)| tag.to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// 关联股票
// ---------------------------------------------------------------------------

/// 内置常用 A 股简称 → 归一化代码（覆盖权重股、行业龙头与政策敏感标的）。
/// 名称在标题/正文中直接命中即计入；正文中的 6 位代码另按前缀识别交易所。
const STOCK_ALIASES: &[(&str, &str)] = &[
    ("贵州茅台", "600519.SH"),
    ("五粮液", "000858.SZ"),
    ("泸州老窖", "000568.SZ"),
    ("山西汾酒", "600809.SH"),
    ("洋河股份", "002304.SZ"),
    ("宁德时代", "300750.SZ"),
    ("比亚迪", "002594.SZ"),
    ("隆基绿能", "601012.SH"),
    ("通威股份", "600438.SH"),
    ("阳光电源", "300274.SZ"),
    ("中国平安", "601318.SH"),
    ("招商银行", "600036.SH"),
    ("工商银行", "601398.SH"),
    ("建设银行", "601939.SH"),
    ("农业银行", "601288.SH"),
    ("中国银行", "601988.SH"),
    ("交通银行", "601328.SH"),
    ("兴业银行", "601166.SH"),
    ("浦发银行", "600000.SH"),
    ("民生银行", "600016.SH"),
    ("中信证券", "600030.SH"),
    ("东方财富", "300059.SZ"),
    ("同花顺", "300033.SZ"),
    ("华泰证券", "601688.SH"),
    ("国泰君安", "601211.SH"),
    ("中国石油", "601857.SH"),
    ("中国石化", "600028.SH"),
    ("中国海油", "600938.SH"),
    ("中国神华", "601088.SH"),
    ("长江电力", "600900.SH"),
    ("中国移动", "600941.SH"),
    ("中国电信", "601728.SH"),
    ("中国联通", "600050.SH"),
    ("中国建筑", "601668.SH"),
    ("中国中铁", "601390.SH"),
    ("中国交建", "601800.SH"),
    ("中国铁建", "601186.SH"),
    ("中国电建", "601669.SH"),
    ("中国中车", "601766.SH"),
    ("中国船舶", "600150.SH"),
    ("中国重工", "601989.SH"),
    ("中航沈飞", "600760.SH"),
    ("航发动力", "600893.SH"),
    ("中航光电", "002179.SZ"),
    ("中芯国际", "688981.SH"),
    ("海光信息", "688041.SH"),
    ("寒武纪", "688256.SH"),
    ("北方华创", "002371.SZ"),
    ("中微公司", "688012.SH"),
    ("韦尔股份", "603501.SH"),
    ("兆易创新", "603986.SH"),
    ("澜起科技", "688008.SH"),
    ("紫光国微", "002049.SZ"),
    ("三安光电", "600703.SH"),
    ("京东方", "000725.SZ"),
    ("立讯精密", "002475.SZ"),
    ("歌尔股份", "002241.SZ"),
    ("工业富联", "601138.SH"),
    ("浪潮信息", "000977.SZ"),
    ("中科曙光", "603019.SH"),
    ("科大讯飞", "002230.SZ"),
    ("海康威视", "002415.SZ"),
    ("大华股份", "002236.SZ"),
    ("恒瑞医药", "600276.SH"),
    ("药明康德", "603259.SH"),
    ("迈瑞医疗", "300760.SZ"),
    ("片仔癀", "600436.SH"),
    ("爱尔眼科", "300015.SZ"),
    ("云南白药", "000538.SZ"),
    ("长春高新", "000661.SZ"),
    ("智飞生物", "300122.SZ"),
    ("复星医药", "600196.SH"),
    ("万华化学", "600309.SH"),
    ("盐湖股份", "000792.SZ"),
    ("紫金矿业", "601899.SH"),
    ("洛阳钼业", "603993.SH"),
    ("北方稀土", "600111.SH"),
    ("中国铝业", "601600.SH"),
    ("宝钢股份", "600019.SH"),
    ("海螺水泥", "600585.SH"),
    ("万科", "000002.SZ"),
    ("保利发展", "600048.SH"),
    ("招商蛇口", "001979.SZ"),
    ("金地集团", "600383.SH"),
    ("伊利股份", "600887.SH"),
    ("海天味业", "603288.SH"),
    ("牧原股份", "002714.SZ"),
    ("温氏股份", "300498.SZ"),
    ("顺丰控股", "002352.SZ"),
    ("京沪高铁", "601816.SH"),
    ("中国国航", "601111.SH"),
    ("南方航空", "600029.SH"),
    ("中国东航", "600115.SH"),
    ("上海机场", "600009.SH"),
    ("三峡能源", "600905.SH"),
    ("国电南瑞", "600406.SH"),
    ("特变电工", "600089.SH"),
    ("亿纬锂能", "300014.SZ"),
    ("天齐锂业", "002466.SZ"),
    ("赣锋锂业", "002460.SZ"),
    ("恩捷股份", "002812.SZ"),
    ("天赐材料", "002709.SZ"),
    ("格力电器", "000651.SZ"),
    ("美的集团", "000333.SZ"),
    ("海尔智家", "600690.SH"),
    ("三一重工", "600031.SH"),
    ("恒立液压", "601100.SH"),
    ("汇川技术", "300124.SZ"),
    ("福耀玻璃", "600660.SH"),
    ("长城汽车", "601633.SH"),
    ("长安汽车", "000625.SZ"),
    ("上汽集团", "600104.SH"),
    ("广汽集团", "601238.SH"),
    ("赛力斯", "601127.SH"),
    ("中远海控", "601919.SH"),
    ("招商轮船", "601872.SH"),
    ("中国中免", "601888.SH"),
    ("分众传媒", "002027.SZ"),
    ("芒果超媒", "300413.SZ"),
    ("东方雨虹", "002271.SZ"),
];

/// 6 位数字按前缀推断交易所（比 `normalize_code` 的首位推断更精确，避免把 688 判成沪市以外的市场）。
fn code_from_digits(digits: &str) -> Option<String> {
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let exch = if digits.starts_with("600")
        || digits.starts_with("601")
        || digits.starts_with("603")
        || digits.starts_with("605")
        || digits.starts_with("688")
        || digits.starts_with("689")
    {
        "SH"
    } else if digits.starts_with("000")
        || digits.starts_with("001")
        || digits.starts_with("002")
        || digits.starts_with("003")
        || digits.starts_with("300")
        || digits.starts_with("301")
    {
        "SZ"
    } else if digits.starts_with("43")
        || digits.starts_with("83")
        || digits.starts_with("87")
        || digits.starts_with("92")
    {
        "BJ"
    } else {
        return None;
    };
    Some(format!("{digits}.{exch}"))
}

/// 扫描文本中恰好 6 位的连续数字串（8 位日期、编号等会被忽略）。
fn find_six_digit_runs(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i - start == 6 {
                out.push(text[start..i].to_string());
            }
        } else {
            i += 1;
        }
    }
    out
}

fn add_score(scores: &mut Vec<(String, usize)>, code: &str, s: usize) {
    if s == 0 {
        return;
    }
    for slot in scores.iter_mut() {
        if slot.0.as_str() == code {
            slot.1 += s;
            return;
        }
    }
    scores.push((code.to_string(), s));
}

/// 关联股票：简称词典命中（标题 ×3 + 正文 ×1）与 6 位代码扫描（标题 ×3 + 正文 ×1）合并计分，
/// 按分数降序、代码升序返回归一化代码。
pub fn match_stocks(title: &str, content: &str) -> Vec<String> {
    let mut scores: Vec<(String, usize)> = Vec::new();
    for &(name, code) in STOCK_ALIASES {
        let s = count_keyword(title, name) * 3 + count_keyword(content, name);
        add_score(&mut scores, code, s);
    }
    for digits in find_six_digit_runs(title) {
        if let Some(code) = code_from_digits(&digits) {
            add_score(&mut scores, &code, 3);
        }
    }
    for digits in find_six_digit_runs(content) {
        if let Some(code) = code_from_digits(&digits) {
            add_score(&mut scores, &code, 1);
        }
    }
    scores.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    scores.into_iter().map(|(c, _)| c).collect()
}

// ---------------------------------------------------------------------------
// 情绪打分
// ---------------------------------------------------------------------------

const POSITIVE_WORDS: &[(&str, i64)] = &[
    ("重大利好", 3),
    ("超预期", 3),
    ("大超预期", 3),
    ("好于预期", 3),
    ("历史新高", 3),
    ("创新高", 3),
    ("涨停", 3),
    ("大涨", 3),
    ("暴涨", 3),
    ("飙升", 3),
    ("翻倍", 3),
    ("扭亏为盈", 3),
    ("扭亏", 3),
    ("业绩大增", 3),
    ("业绩预增", 2),
    ("预增", 2),
    ("获批", 3),
    ("批准", 2),
    ("核准", 2),
    ("利好", 2),
    ("降准", 2),
    ("降息", 2),
    ("减税", 2),
    ("降费", 2),
    ("下调存款准备金率", 2),
    ("下调利率", 2),
    ("下调LPR", 2),
    ("下调首付比例", 2),
    ("下调印花税", 2),
    ("下调关税", 2),
    ("增长", 2),
    ("上涨", 2),
    ("回升", 2),
    ("回暖", 2),
    ("改善", 2),
    ("提升", 2),
    ("扩大", 2),
    ("加快", 2),
    ("突破", 2),
    ("中标", 2),
    ("签约", 2),
    ("回购", 2),
    ("增持", 2),
    ("分红", 2),
    ("盈利", 2),
    ("复苏", 2),
    ("强劲", 2),
    ("扩产", 2),
    ("提速", 2),
    ("松绑", 2),
    ("放宽", 2),
    ("加码", 2),
    ("提振", 2),
    ("受益", 2),
    ("刺激", 2),
    ("反弹", 2),
    ("企稳", 2),
    ("修复", 1),
    ("推动", 1),
    ("支持", 1),
    ("鼓励", 1),
    ("促进", 1),
    ("加强", 1),
    ("优化", 1),
    ("稳定", 1),
    ("平稳", 1),
    ("稳健", 1),
    ("向好", 1),
    ("积极", 1),
    ("活跃", 1),
    ("机遇", 1),
    ("新进展", 1),
    ("落地", 1),
    ("推进", 1),
    ("启动", 1),
];

const NEGATIVE_WORDS: &[(&str, i64)] = &[
    ("重大利空", 3),
    ("爆雷", 3),
    ("暴雷", 3),
    ("跌停", 3),
    ("暴跌", 3),
    ("大跌", 3),
    ("闪崩", 3),
    ("崩盘", 3),
    ("退市", 3),
    ("破产", 3),
    ("违约", 3),
    ("立案调查", 3),
    ("被立案", 3),
    ("重大违法", 3),
    ("强制退市", 3),
    ("巨亏", 3),
    ("亏损扩大", 3),
    ("重挫", 3),
    ("腰斩", 3),
    ("历史新低", 3),
    ("创新低", 3),
    ("断崖", 2),
    ("利空", 2),
    ("下降", 2),
    ("下跌", 2),
    ("下滑", 2),
    ("回落", 2),
    ("萎缩", 2),
    ("恶化", 2),
    ("亏损", 2),
    ("预亏", 2),
    ("预减", 2),
    ("减持", 2),
    ("处罚", 2),
    ("罚款", 2),
    ("收紧", 2),
    ("暂停", 2),
    ("终止", 2),
    ("撤回", 2),
    ("停产", 2),
    ("限产", 2),
    ("裁员", 2),
    ("加息", 2),
    ("违规", 2),
    ("冻结", 2),
    ("立案", 2),
    ("下调评级", 2),
    ("下调预期", 2),
    ("下调业绩", 2),
    ("下调目标价", 2),
    ("下调价格", 2),
    ("下调售价", 2),
    ("下调盈利预测", 2),
    ("监管函", 2),
    ("问询函", 2),
    ("警示函", 2),
    ("降级", 2),
    ("警告", 1),
    ("风险", 1),
    ("取消", 1),
    ("调查", 1),
    ("诉讼", 1),
    ("退坡", 1),
    ("承压", 1),
    ("放缓", 1),
    ("减弱", 1),
    ("疲软", 1),
    ("低迷", 1),
    ("担忧", 1),
    ("压力", 1),
    ("不确定性", 1),
    ("冲击", 1),
    ("扰动", 1),
    ("回调", 1),
    ("调整", 1),
    ("波动", 1),
];

/// 否定词（多字，避免「不断增长」被误翻）。
const NEGATIONS: &[&str] = &[
    "并未",
    "尚未",
    "没有",
    "难以",
    "避免",
    "防止",
    "防范",
    "化解",
    "严禁",
    "禁止",
    "不得",
    "杜绝",
    "遏制",
    "不再",
    "不会",
    "不可能",
    "无意",
    "不计划",
    "不进行",
    "不存在",
    "未能",
    "未予",
    "未获",
    "未出现",
    "暂不",
    "无需",
];

/// 词前 6 个字内是否出现否定词（「不断增长」「不仅增长」等不算否定）。
fn is_negated(prefix: &str) -> bool {
    let tail: String = prefix
        .chars()
        .rev()
        .take(6)
        .collect::<Vec<char>>()
        .into_iter()
        .rev()
        .collect();
    if tail.ends_with("不断")
        || tail.ends_with("不仅")
        || tail.ends_with("不但")
        || tail.ends_with("不只")
        || tail.ends_with("不光")
        || tail.ends_with("不住")
    {
        return false;
    }
    if tail.ends_with('不') || tail.ends_with('未') || tail.ends_with('没') {
        return true;
    }
    NEGATIONS.iter().any(|n| tail.contains(n))
}

fn apply_words(
    text: &str,
    words: &[(&str, i64)],
    mult: i64,
    is_negative: bool,
    pos: &mut i64,
    neg: &mut i64,
) {
    for &(word, weight) in words {
        for (idx, _) in text.match_indices(word) {
            let negated = is_negated(&text[..idx]);
            let mut delta = weight * mult;
            if negated {
                delta = -delta;
            }
            if is_negative {
                delta = -delta;
            }
            if delta > 0 {
                *pos += delta;
            } else {
                *neg += -delta;
            }
        }
    }
}

/// 情绪打分：正/负词典加权（标题 ×2 + 正文 ×1），否定词翻转极性。
/// 返回 `(score, label)`：`score ∈ (-1, 1)`，`|score| >= 0.4` 判为 `利好` / `利空`，否则 `中性`。
pub fn score_sentiment(title: &str, content: &str) -> (f64, &'static str) {
    let mut pos = 0i64;
    let mut neg = 0i64;
    apply_words(title, POSITIVE_WORDS, 2, false, &mut pos, &mut neg);
    apply_words(title, NEGATIVE_WORDS, 2, true, &mut pos, &mut neg);
    apply_words(content, POSITIVE_WORDS, 1, false, &mut pos, &mut neg);
    apply_words(content, NEGATIVE_WORDS, 1, true, &mut pos, &mut neg);
    let raw = pos - neg;
    let norm = raw as f64 / (raw.abs() as f64 + 4.0);
    let score = (norm * 100.0).round() / 100.0;
    let label = if score >= 0.4 {
        "利好"
    } else if score <= -0.4 {
        "利空"
    } else {
        "中性"
    };
    (score, label)
}

// ---------------------------------------------------------------------------
// 重要度
// ---------------------------------------------------------------------------

const HIGH_IMPACT_WORDS: &[&str] = &[
    "中共中央",
    "国务院",
    "中央经济工作会议",
    "中央政治局",
    "政治局会议",
    "两会",
    "政府工作报告",
    "货币政策委员会",
    "人民银行",
    "央行",
    "证监会",
    "金融监管总局",
    "财政部",
    "发改委",
    "发展改革委",
    "降准",
    "降息",
    "印花税",
    "注册制",
    "中长期资金",
    "市值管理",
    "特别国债",
    "专项债",
    "化债",
];

/// 重要度 0..100：来源基础分（国务院/部委/监管机构 > 交易所 > 财经媒体）+ 分类加成 + 高影响关键词（最多 +20）。
pub fn score_importance(source: &str, title: &str, content: &str, category: Category) -> u8 {
    let base: i64 = match source {
        "govcn" => 70,
        "csrc" | "csrc_policy" => 68,
        "pbc" => 68,
        "ndrc" | "mof" => 64,
        "sse" | "szse" => 60,
        "eastmoney" => 52,
        "cls" => 46,
        _ => 42,
    };
    let cat_bonus: i64 = match category {
        Category::Policy => 12,
        Category::Macro => 8,
        Category::Industry => 4,
        Category::Company => 2,
        Category::Market | Category::Other => 0,
    };
    let mut kw = 0i64;
    for &w in HIGH_IMPACT_WORDS {
        if count_keyword(title, w) > 0 || count_keyword(content, w) > 0 {
            kw += 10;
        }
    }
    let kw = kw.min(20);
    (base + cat_bonus + kw).clamp(0, 100) as u8
}

/// 一次性给出分类、标签、关联股票、情绪与重要度。
pub fn classify_item(source: &str, title: &str, content: &str) -> Classification {
    let category = classify_category(title, content);
    let (sentiment, label) = score_sentiment(title, content);
    Classification {
        category,
        tags: extract_tags(title, content),
        stocks: match_stocks(title, content),
        sentiment,
        sentiment_label: label.to_string(),
        importance: score_importance(source, title, content, category),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn category_parse_roundtrip() {
        for &c in CATEGORIES {
            assert_eq!(Category::parse(c.name()), Some(c));
        }
        assert_eq!(Category::parse("policy"), Some(Category::Policy));
        assert_eq!(Category::parse("MACRO"), Some(Category::Macro));
        assert_eq!(Category::parse("不存在"), None);
    }

    #[test]
    fn category_policy_for_state_council_and_regulators() {
        assert_eq!(
            classify_category(
                "中共中央办公厅 国务院办公厅印发《关于做好2027年元旦春节期间有关工作的通知》",
                ""
            ),
            Category::Policy
        );
        assert_eq!(
            classify_category("中国证监会发布《期货公司监督管理办法》及配套实施公告", ""),
            Category::Policy
        );
        assert_eq!(
            classify_category("中国人民银行货币政策委员会召开2026年第四季度例会", ""),
            Category::Policy
        );
        assert_eq!(
            classify_category("国家发展改革委召开基础设施REITs工作协调推进会", ""),
            Category::Policy
        );
        assert_eq!(
            classify_category("上交所党委传达学习贯彻中央经济工作会议精神", ""),
            Category::Policy
        );
    }

    #[test]
    fn category_macro_industry_company_market() {
        assert_eq!(
            classify_category("全国财政工作会议在北京召开", ""),
            Category::Macro
        );
        assert_eq!(
            classify_category(
                "地方化债、跨境波动、数据安全 2027年这些重点领域风险防控将迎来新考题",
                ""
            ),
            Category::Macro
        );
        assert_eq!(
            classify_category("事关医保、税费、汽车 这些新规1月1日起实施", ""),
            Category::Industry
        );
        assert_eq!(
            classify_category("深交所“上市公司全球行”活动走进人工智能产业链公司", ""),
            Category::Industry
        );
        assert_eq!(
            classify_category("优邦科技在深交所上市", ""),
            Category::Company
        );
        assert_eq!(
            classify_category("沪指收评：三大指数集体上涨，成交额再破万亿", ""),
            Category::Market
        );
        assert_eq!(classify_category("今日天气晴", ""), Category::Other);
    }

    #[test]
    fn tags_are_ranked_and_capped() {
        let tags = extract_tags(
            "央行宣布下调存款准备金率0.5个百分点，释放长期流动性约1万亿元",
            "",
        );
        assert_eq!(tags, vec!["货币政策".to_string()]);

        let tags = extract_tags("国务院印发《关于促进新能源汽车产业高质量发展的指导意见》", "");
        assert_eq!(tags.first().map(|s| s.as_str()), Some("新能源"));
        assert!(tags.contains(&"汽车".to_string()));

        let tags = extract_tags(
            "证监会：推动中长期资金入市，支持房地产企业合理融资，促进半导体产业国产替代",
            "",
        );
        assert!(tags.contains(&"资本市场监管".to_string()));
        assert!(tags.contains(&"房地产".to_string()));
        assert!(tags.contains(&"半导体".to_string()));
        assert!(tags.len() <= MAX_TAGS);

        assert!(extract_tags("普通的一则通知", "").is_empty());
    }

    #[test]
    fn ascii_keywords_need_word_boundaries() {
        // "AI" 不应命中 "CAIRO"
        assert_eq!(count_keyword("CAIRO meeting", "AI"), 0);
        assert_eq!(count_keyword("AI 大模型", "AI"), 1);
        assert_eq!(count_keyword("发展AI产业", "AI"), 1);
    }

    #[test]
    fn stocks_by_alias_and_code() {
        assert_eq!(
            match_stocks("贵州茅台发布2025年度分红方案", ""),
            vec!["600519.SH".to_string()]
        );
        assert_eq!(
            match_stocks("宁德时代与比亚迪签署合作协议", ""),
            vec!["002594.SZ".to_string(), "300750.SZ".to_string()]
        );
        assert_eq!(
            match_stocks("关注000001和300750的走势", ""),
            vec!["000001.SZ".to_string(), "300750.SZ".to_string()]
        );
        assert_eq!(
            match_stocks("公司代码600519，公告编号2026122839", ""),
            vec!["600519.SH".to_string()]
        );
        // 8 位数字编号与无效前缀不识别
        assert!(match_stocks("公告编号20261228", "").is_empty());
        assert!(match_stocks("订单金额 999999 元", "").is_empty());
    }

    #[test]
    fn code_prefix_mapping() {
        assert_eq!(code_from_digits("600519").as_deref(), Some("600519.SH"));
        assert_eq!(code_from_digits("688981").as_deref(), Some("688981.SH"));
        assert_eq!(code_from_digits("300750").as_deref(), Some("300750.SZ"));
        assert_eq!(code_from_digits("000858").as_deref(), Some("000858.SZ"));
        assert_eq!(code_from_digits("920001").as_deref(), Some("920001.BJ"));
        assert_eq!(code_from_digits("830799").as_deref(), Some("830799.BJ"));
        assert_eq!(code_from_digits("12345"), None);
        assert_eq!(code_from_digits("999999"), None);
    }

    #[test]
    fn sentiment_positive_neutral_negative() {
        let (s, label) = score_sentiment("某公司发布回购方案，拟回购股份用于股权激励", "");
        assert_eq!(label, "利好");
        assert!(s >= 0.4);

        let (s, label) = score_sentiment("某公司业绩预亏，股东拟减持", "");
        assert_eq!(label, "利空");
        assert!(s <= -0.4);

        let (s, label) = score_sentiment("国务院办公厅印发通知", "");
        assert_eq!(label, "中性");
        assert_eq!(s, 0.0);

        let (s, label) = score_sentiment("央行宣布下调存款准备金率0.5个百分点", "");
        assert_eq!(label, "利好");
        assert!(s > 0.0);
    }

    #[test]
    fn sentiment_negation_flips_polarity() {
        // 「承诺不减持」应判为偏利好
        let (s, label) = score_sentiment("公司公告：控股股东承诺不减持", "");
        assert_eq!(label, "利好");
        assert!(s > 0.0);

        // 「不断增长」中的「不」不构成否定
        let (s, _) = score_sentiment("公司营收不断增长", "");
        assert!(s > 0.0);

        // 「防止市场大幅下跌」→ 偏利好
        let (s, _) = score_sentiment("政策着力防止市场大幅下跌", "");
        assert!(s > 0.0);

        // 「下调评级」为利空，而「下调存款准备金率」为利好
        let (s, _) = score_sentiment("机构下调评级", "");
        assert!(s < 0.0);
        let (s, _) = score_sentiment("央行下调存款准备金率", "");
        assert!(s > 0.0);
    }

    #[test]
    fn importance_ranks_official_sources_higher() {
        let gov = score_importance(
            "govcn",
            "中共中央办公厅 国务院办公厅印发《关于做好2027年元旦春节期间有关工作的通知》",
            "",
            Category::Policy,
        );
        let em = score_importance(
            "eastmoney",
            "早读｜多架美国空军加油机向佛罗里达州集结",
            "",
            Category::Other,
        );
        assert!(gov >= 80, "govcn 重要度应 >= 80，实际 {gov}");
        assert!(em <= 60, "eastmoney 普通资讯重要度应 <= 60，实际 {em}");
        assert!(gov > em);

        let pbc = score_importance(
            "pbc",
            "中国人民银行货币政策委员会召开2026年第四季度例会",
            "",
            Category::Policy,
        );
        assert!(pbc >= 80, "央行货币政策委员会例会重要度应 >= 80，实际 {pbc}");
    }

    #[test]
    fn classify_item_bundles_everything() {
        let c = classify_item(
            "pbc",
            "中国人民银行宣布下调存款准备金率0.5个百分点，释放长期流动性约1万亿元",
            "",
        );
        assert_eq!(c.category, Category::Policy);
        assert_eq!(c.sentiment_label, "利好");
        assert!(c.tags.contains(&"货币政策".to_string()));
        assert!(c.importance >= 80);
    }
}
