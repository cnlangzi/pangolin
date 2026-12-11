use super::*;

#[test]
fn parse_status_filter_handles_csv() {
    assert_eq!(parse_status_filter(None), Vec::<CertStatus>::new());
    assert_eq!(parse_status_filter(Some("")), Vec::<CertStatus>::new());
    assert_eq!(
        parse_status_filter(Some("failed")),
        vec![CertStatus::Failed]
    );
    assert_eq!(
        parse_status_filter(Some("pending,issuing")),
        vec![CertStatus::Pending, CertStatus::Issuing]
    );
    // Whitespace, duplicates, and unknown tokens are tolerated.
    assert_eq!(
        parse_status_filter(Some("failed,  failed, garbage,issued")),
        vec![CertStatus::Failed, CertStatus::Issued]
    );
    // All-unknown → empty (caller falls back to list_certs).
    assert_eq!(
        parse_status_filter(Some("garbage")),
        Vec::<CertStatus>::new()
    );
}
