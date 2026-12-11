use super::relative_time;
use crate::i18n::Lang;
use chrono::{Duration, Utc};

#[test]
fn relative_time_buckets() {
    let now = Utc::now();
    // The English wording must not change.
    assert_eq!(
        relative_time(now - Duration::seconds(5), now, Lang::En),
        "5s ago"
    );
    assert_eq!(
        relative_time(now - Duration::seconds(59), now, Lang::En),
        "59s ago"
    );
    assert_eq!(
        relative_time(now - Duration::seconds(60), now, Lang::En),
        "1m ago"
    );
    assert_eq!(
        relative_time(now - Duration::minutes(59), now, Lang::En),
        "59m ago"
    );
    assert_eq!(
        relative_time(now - Duration::minutes(60), now, Lang::En),
        "1h ago"
    );
    assert_eq!(
        relative_time(now - Duration::hours(23), now, Lang::En),
        "23h ago"
    );
    assert_eq!(
        relative_time(now - Duration::hours(24), now, Lang::En),
        "1d ago"
    );
    assert_eq!(
        relative_time(now - Duration::days(30), now, Lang::En),
        "30d ago"
    );
    // Clock skew falls back to a literal string rather than printing
    // a negative number.
    assert_eq!(
        relative_time(now + Duration::seconds(10), now, Lang::En),
        "in the future"
    );
}

#[test]
fn relative_time_buckets_in_every_language() {
    let now = Utc::now();
    // Every language renders the same buckets; only the wording
    // differs. The English wording is pinned by
    // `relative_time_buckets`, the Chinese one by the table below.
    //
    // The lookup is an exhaustive `match` on purpose: a new
    // `Lang` variant does not compile until it comes with its
    // wording, so a third language cannot slip past this test.
    let wording = |lang: Lang| -> (&'static str, &'static str, &'static str) {
        match lang {
            Lang::En => ("5s ago", "1d ago", "in the future"),
            Lang::ZhCn => ("5 秒前", "1 天前", "时间在未来"),
        }
    };
    for lang in Lang::ALL {
        let (seconds, days, future) = wording(lang);
        assert_eq!(
            relative_time(now - Duration::seconds(5), now, lang),
            seconds
        );
        assert_eq!(relative_time(now - Duration::hours(24), now, lang), days);
        assert_eq!(
            relative_time(now + Duration::seconds(10), now, lang),
            future
        );
    }
}
