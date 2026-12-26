use super::*;
use pangolin_core::cache::CACHE_ENTRY_PAGE_SIZE;

/// One object, as a tier sees it.
fn entry(digest: u128, host: &str, path: &str, size: u64) -> TierEntry {
    TierEntry {
        digest,
        label: Arc::new(CacheEntryLabel::new(host, path, "gzip")),
        size,
        created: 1_000,
        fresh_until: 2_000,
        last_used: 1_500,
        hits: 3,
        is_primary: true,
    }
}

/// The same object, as the other tier sees it.
fn other_tier(source: &TierEntry, hits: u64) -> TierEntry {
    TierEntry {
        hits,
        ..TierEntry {
            digest: source.digest,
            label: source.label.clone(),
            size: source.size,
            created: source.created,
            fresh_until: source.fresh_until,
            last_used: source.last_used,
            hits: 0,
            is_primary: source.is_primary,
        }
    }
}

/// The catalog lists the objects of both tiers, merged by digest.
#[test]
fn the_catalog_merges_the_two_tiers() {
    let in_memory = entry(1, "a.example.com", "/a.css", 100);
    let on_disk = entry(2, "b.example.com", "/b.css", 200);
    let page = page(
        vec![in_memory.clone()],
        vec![on_disk],
        &CacheEntryQuery::default(),
    );

    assert_eq!(page.total, 2, "both objects must be listed");
    let first = page
        .entries
        .iter()
        .find(|row| row.label.host == "a.example.com")
        .expect("the memory object");
    assert!(first.in_memory, "the memory tier must be marked");
    assert!(!first.on_disk, "the disk tier must not be marked");
    let second = page
        .entries
        .iter()
        .find(|row| row.label.host == "b.example.com")
        .expect("the disk object");
    assert!(!second.in_memory, "the memory tier must not be marked");
    assert!(second.on_disk, "the disk tier must be marked");
}

/// An object that sits in both tiers is one row.
#[test]
fn an_object_in_both_tiers_appears_once() {
    let in_memory = entry(1, "a.example.com", "/a.css", 100);
    let on_disk = other_tier(&in_memory, 7);
    let page = page(vec![in_memory], vec![on_disk], &CacheEntryQuery::default());

    assert_eq!(page.total, 1, "the object must be listed once");
    let row = &page.entries[0];
    assert!(row.in_memory && row.on_disk, "both tiers must be marked");
    // The two tiers hold the same body: the object's size is counted
    // once, not twice.
    assert_eq!(row.size, 100, "the size must not be summed");
    assert_eq!(row.hits, 10, "the hit counts must be summed");
}

/// The size of an object in both tiers is the body's size.
///
/// The disk tier's occupancy includes the metadata file; the object's
/// own size does not (issue #418).
#[test]
fn the_size_of_an_object_is_its_body() {
    let in_memory = entry(1, "a.example.com", "/a.css", 100);
    let mut on_disk = other_tier(&in_memory, 0);
    // The disk tier counts the metadata file as well.
    on_disk.size = 142;
    let page = page(vec![in_memory], vec![on_disk], &CacheEntryQuery::default());

    assert_eq!(page.entries[0].size, 142, "the larger size wins");
}

/// The filter ignores the case.
///
/// The labels carry a lowercased host, and the operator types what it
/// sees in the address bar (issue #418).
#[test]
fn the_filter_ignores_the_case() {
    let objects = vec![entry(1, "a.example.com", "/css/A.CSS", 100)];
    let by_host = page(
        objects.clone(),
        Vec::new(),
        &CacheEntryQuery {
            host: Some("A.Example.COM".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(by_host.total, 1, "the host filter must ignore the case");

    let by_path = page(
        objects,
        Vec::new(),
        &CacheEntryQuery {
            path: Some("/css/a.css".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(by_path.total, 1, "the path filter must ignore the case");
}

/// The listing filters by a host substring and by a path substring.
#[test]
fn the_listing_filters_by_host_and_path() {
    let objects = vec![
        entry(1, "a.example.com", "/css/a.css", 100),
        entry(2, "b.example.com", "/js/b.js", 200),
        entry(3, "c.example.com", "/css/c.css", 300),
    ];

    let by_host = page(
        objects.clone(),
        Vec::new(),
        &CacheEntryQuery {
            host: Some("example.com".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(by_host.total, 3, "every host carries the substring");

    let by_host = page(
        objects.clone(),
        Vec::new(),
        &CacheEntryQuery {
            host: Some("b.".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(by_host.total, 1, "only one host carries the substring");

    let by_path = page(
        objects.clone(),
        Vec::new(),
        &CacheEntryQuery {
            path: Some("/css/".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(by_path.total, 2, "two paths carry the substring");

    let by_both = page(
        objects,
        Vec::new(),
        &CacheEntryQuery {
            host: Some("c.".to_string()),
            path: Some("/js/".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(by_both.total, 0, "the two filters are combined");
}

/// The listing filters by the tier that holds the object.
#[test]
fn the_listing_filters_by_tier() {
    let in_memory = entry(1, "a.example.com", "/a.css", 100);
    let on_disk = entry(2, "b.example.com", "/b.css", 200);

    let memory = page(
        vec![in_memory.clone()],
        vec![on_disk.clone()],
        &CacheEntryQuery {
            tier: Some(CacheTier::Memory),
            ..Default::default()
        },
    );
    assert_eq!(memory.total, 1, "one object is in memory");
    assert!(memory.entries[0].in_memory);

    let disk = page(
        vec![in_memory.clone()],
        vec![on_disk.clone()],
        &CacheEntryQuery {
            tier: Some(CacheTier::Disk),
            ..Default::default()
        },
    );
    assert_eq!(disk.total, 1, "one object is on the disk");
    assert!(disk.entries[0].on_disk);

    // An object in both tiers is kept by both filters.
    let both = page(
        vec![in_memory.clone()],
        vec![other_tier(&in_memory, 0)],
        &CacheEntryQuery {
            tier: Some(CacheTier::Memory),
            ..Default::default()
        },
    );
    assert_eq!(both.total, 1, "the object is in memory");
}

/// The listing sorts by size, descending.
#[test]
fn the_listing_sorts_by_size() {
    let objects = vec![
        entry(1, "a.example.com", "/a.css", 100),
        entry(2, "b.example.com", "/b.css", 300),
        entry(3, "c.example.com", "/c.css", 200),
    ];
    let page = page(
        objects,
        Vec::new(),
        &CacheEntryQuery {
            sort: CacheEntrySort::Size,
            ..Default::default()
        },
    );
    let sizes: Vec<u64> = page.entries.iter().map(|row| row.size).collect();
    assert_eq!(sizes, vec![300, 200, 100], "the biggest object comes first");
}

/// The listing sorts by the last use, descending.
#[test]
fn the_listing_sorts_by_last_use() {
    let mut old = entry(1, "a.example.com", "/a.css", 100);
    old.last_used = 100;
    let mut new = entry(2, "b.example.com", "/b.css", 200);
    new.last_used = 900;
    let page = page(
        vec![old, new],
        Vec::new(),
        &CacheEntryQuery {
            sort: CacheEntrySort::LastUsed,
            ..Default::default()
        },
    );
    let hosts: Vec<&str> = page
        .entries
        .iter()
        .map(|row| row.label.host.as_str())
        .collect();
    assert_eq!(
        hosts,
        vec!["b.example.com", "a.example.com"],
        "the most recently used object comes first"
    );
}

/// The listing pages fifty rows at a time.
#[test]
fn the_listing_pages_fifty_rows_at_a_time() {
    let objects: Vec<TierEntry> = (0..120)
        .map(|index| {
            entry(
                u128::from(index as u32) + 1,
                "a.example.com",
                &format!("/a{index}.css"),
                100,
            )
        })
        .collect();

    let first = page(objects.clone(), Vec::new(), &CacheEntryQuery::default());
    assert_eq!(first.total, 120, "the total counts every match");
    assert_eq!(
        first.entries.len(),
        CACHE_ENTRY_PAGE_SIZE,
        "the page holds 50 rows"
    );
    assert_eq!(first.page_count, 3, "120 rows are three pages");

    let second = page(
        objects.clone(),
        Vec::new(),
        &CacheEntryQuery {
            page: 1,
            ..Default::default()
        },
    );
    assert_eq!(
        second.entries.len(),
        CACHE_ENTRY_PAGE_SIZE,
        "the page holds 50 rows"
    );
    assert_eq!(second.page, 1);
    assert_ne!(
        second.entries[0].digest, first.entries[0].digest,
        "the second page holds other rows"
    );

    let last = page(
        objects,
        Vec::new(),
        &CacheEntryQuery {
            page: 2,
            ..Default::default()
        },
    );
    assert_eq!(last.entries.len(), 20, "the last page holds the rest");
}

/// A page past the last one is clamped to the last page that has rows.
#[test]
fn the_page_past_the_last_one_is_clamped() {
    let objects = vec![entry(1, "a.example.com", "/a.css", 100)];
    let page = page(
        objects,
        Vec::new(),
        &CacheEntryQuery {
            page: 9,
            ..Default::default()
        },
    );
    assert_eq!(page.page, 0, "the page is clamped to the last one");
    assert_eq!(page.entries.len(), 1, "the rows are still there");
}

/// A filter that matches nothing answers with an empty page.
#[test]
fn a_filter_that_matches_nothing_answers_with_an_empty_page() {
    let objects = vec![entry(1, "a.example.com", "/a.css", 100)];
    let page = page(
        objects,
        Vec::new(),
        &CacheEntryQuery {
            host: Some("nothing.example.com".to_string()),
            ..Default::default()
        },
    );
    assert_eq!(page.total, 0, "nothing matched");
    assert_eq!(page.page_count, 0, "there is no page");
    assert!(page.entries.is_empty(), "there are no rows");
}

/// The page carries the totals of the whole filtered set.
#[test]
fn the_page_carries_the_totals_of_the_filtered_set() {
    let objects = vec![
        entry(1, "a.example.com", "/a.css", 100),
        entry(2, "b.example.com", "/b.css", 250),
    ];
    let page = page(objects, Vec::new(), &CacheEntryQuery::default());
    assert_eq!(page.total, 2);
    assert_eq!(page.total_bytes, 350, "the totals describe the whole set");
}
