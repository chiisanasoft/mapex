//! Python の参照実装（testbed/lib/mapcalc.py）との突き合わせ。
//!
//! `tests/fixtures/mapcalc_vectors.txt` は `tests/fixtures/gen_mapcalc_vectors.py` の出力で、
//! mapcalc.py の計算結果をそのまま書き出したもの。同じ入力で mapex-core の結果が一致することを確認する。

use mapex_core::{CeAddressFormat, MapRule, compute};

const VECTORS: &str = include_str!("fixtures/mapcalc_vectors.txt");

#[test]
fn matches_python_reference() {
    let mut checked = 0;
    for line in VECTORS
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
    {
        let f: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(f.len(), 16, "列数が違う: {line}");
        let format: CeAddressFormat = f[5].parse().unwrap();
        let rule = MapRule {
            ipv6_prefix: f[0].parse().unwrap(),
            ipv4_prefix: f[1].parse().unwrap(),
            ea_bits: f[2].parse().unwrap(),
            psid_offset: f[3].parse().unwrap(),
            explicit_psid: None,
            br_address: "2001:db8:ffff::1".parse().unwrap(),
            ce_address_format: format,
        };
        let p = compute(&rule, &f[4].parse().unwrap()).unwrap_or_else(|e| panic!("{line}: {e}"));

        assert_eq!(p.ipv4.to_string(), f[6], "ipv4: {line}");
        assert_eq!(p.ports.psid().to_string(), f[7], "psid: {line}");
        assert_eq!(p.ports.psid_len().to_string(), f[8], "psid_len: {line}");
        assert_eq!(p.ea.to_string(), f[9], "ea: {line}");
        assert_eq!(p.ce_address.to_string(), f[10], "ce_addr: {line}");
        assert_eq!(p.ports.port_mask().to_string(), f[11], "port_mask: {line}");
        assert_eq!(
            p.ports.port_match().to_string(),
            f[12],
            "port_match: {line}"
        );
        assert_eq!(p.ports.min_port().to_string(), f[13], "min_port: {line}");
        assert_eq!(p.ports.count().to_string(), f[14], "port_count: {line}");
        let ranges: Vec<String> = p
            .ports
            .ranges()
            .map(|r| format!("{}-{}", r.start(), r.end()))
            .collect();
        assert_eq!(ranges.join(","), f[15], "ranges: {line}");
        checked += 1;
    }
    // 生成スクリプトの件数（30 プレフィックス × 2 形式）。ファイルが空のまま合格しないようにする
    assert_eq!(checked, 60);
}
