//! 真实网络抓取验证（手工运行，不参与 CI）：
//! `cargo test -p qrealtime --test live_policy -- --ignored --nocapture`
use qrealtime::{classify_item, fetch_news_from, fetch_policy, fetch_policy_from, HttpClient, NewsSource, POLICY_SOURCES};

#[test]
#[ignore = "live network"]
fn live_policy_fetch_counts() {
    let client = HttpClient::default_client();
    let mut ok = 0usize;
    let mut total = 0usize;
    for &src in POLICY_SOURCES {
        match fetch_policy_from(&client, src, 10) {
            Ok(items) => {
                ok += 1;
                total += items.len();
                let first = items.first().map(|i| {
                    format!(
                        "{} | {} | {} | tags={:?} stocks={:?} sent={:?} imp={}",
                        i.title, i.category.name(), i.id, i.tags, i.stocks, i.sentiment_label, i.importance
                    )
                });
                eprintln!("LIVE source={} items={} first={:?}", src.name(), items.len(), first);
                if matches!(src.name(), "csrc" | "csrc_policy" | "pbc" | "cls") { for it in &items { eprintln!("   - [{}] {} {}", it.id, it.title, it.url); } }
            }
            Err(e) => eprintln!("LIVE source={} ERROR: {}", src.name(), e),
        }
    }
    eprintln!("LIVE ok_sources={}/{} total_items={}", ok, POLICY_SOURCES.len(), total);
    match fetch_news_from(&client, NewsSource::Cls, 10) {
        Ok(news) => {
            eprintln!("LIVE cls_news={}", news.len());
            for n in &news {
                let c = classify_item(&n.source, &n.title, &n.content);
                eprintln!("   cls [{}] {} | url_empty={}", c.category.name(), n.title, n.url.is_empty());
            }
        }
        Err(e) => eprintln!("LIVE cls_news ERROR: {}", e),
    }
    match fetch_policy(20) {
        Ok(items) => {
            eprintln!("LIVE fetch_policy(20) => {} items", items.len());
            for it in items.iter().take(5) {
                eprintln!("  [{}] {} | {} | {}", it.source, it.category.name(), it.title, it.tags.join(","));
            }
        }
        Err(e) => eprintln!("LIVE fetch_policy ERROR: {}", e),
    }
}
