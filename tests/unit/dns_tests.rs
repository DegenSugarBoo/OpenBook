use super::*;

#[test]
fn parses_a_records_only() {
    let body = r#"{"Status":0,"Answer":[
        {"name":"fstream.binance.com","type":5,"data":"x.cloudfront.net."},
        {"name":"x.cloudfront.net","type":1,"data":"13.32.1.2"},
        {"name":"x.cloudfront.net","type":1,"data":"13.32.1.3"}]}"#;
    let ips = parse_doh(body);
    assert_eq!(ips.len(), 2);
    assert!(parse_doh("not json").is_empty());
    assert!(parse_doh(r#"{"Status":3}"#).is_empty());
}

#[test]
fn sinkhole_addresses() {
    for ip in [
        "0.0.0.0",
        "127.0.0.1",
        "10.1.2.3",
        "192.168.1.1",
        "100.64.0.1",
        "169.254.1.1",
        "::1",
    ] {
        assert!(is_sinkhole(&ip.parse().unwrap()), "{ip}");
    }
    for ip in ["13.32.1.2", "1.1.1.1", "100.128.0.1", "2600:9000::1"] {
        assert!(!is_sinkhole(&ip.parse().unwrap()), "{ip}");
    }
}

#[test]
fn policy_parsing() {
    assert_eq!(Policy::parse(None), Policy::Auto);
    assert_eq!(Policy::parse(Some("auto")), Policy::Auto);
    assert_eq!(Policy::parse(Some("OFF")), Policy::Off);
    assert_eq!(Policy::parse(Some("0")), Policy::Off);
    assert_eq!(Policy::parse(Some("force")), Policy::Force);
    assert_eq!(Policy::parse(Some("junk")), Policy::Auto);
}

#[test]
fn a_failed_system_address_is_remembered() {
    // Seed the cache as if the system resolver had answered with a sinkhole.
    let sink: IpAddr = "49.44.79.236".parse().unwrap();
    state().cache.insert(
        "a.test-sinkhole.invalid".into(),
        (Instant::now(), vec![sink], false),
    );
    if policy() != Policy::Auto {
        return;
    }
    assert!(distrust_system("a.test-sinkhole.invalid"));
    assert!(
        !distrust_system("a.test-sinkhole.invalid"),
        "only once per host"
    );
    let st = state();
    assert!(st.bad_ips.contains(&sink));
    assert!(!st.cache.contains_key("a.test-sinkhole.invalid"));
}
