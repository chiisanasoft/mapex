//! MAP ルールからのパラメータ計算。アドレスはすべてドキュメント用。

use std::net::{Ipv4Addr, Ipv6Addr};

use mapex_core::{
    CeAddressFormat, ExplicitPsid, Ipv6Prefix, MapError, MapRule, PortSetError, compute, resolve,
    select_rule,
};

fn v6p(s: &str) -> Ipv6Prefix {
    s.parse().unwrap()
}

fn v6(s: &str) -> Ipv6Addr {
    s.parse().unwrap()
}

fn rule(v6: &str, v4: &str, ea_bits: u8, psid_offset: u8, fmt: CeAddressFormat) -> MapRule {
    MapRule {
        ipv6_prefix: v6.parse().unwrap(),
        ipv4_prefix: v4.parse().unwrap(),
        ea_bits,
        psid_offset,
        explicit_psid: None,
        br_address: "2001:db8:ffff::1".parse().unwrap(),
        ce_address_format: fmt,
    }
}

/// 学習用の仮ルール（docs/mapex.md §5、testbed/env.sh）。
fn study_rule(fmt: CeAddressFormat) -> MapRule {
    rule("2001:db8::/40", "192.0.2.0/24", 16, 4, fmt)
}

#[test]
fn study_rule_example() {
    let p = compute(
        &study_rule(CeAddressFormat::Rfc7597),
        &v6p("2001:db8:42:a700::/56"),
    )
    .unwrap();
    assert_eq!(p.ipv4, Ipv4Addr::new(192, 0, 2, 66));
    assert_eq!(p.ea, 0x42a7);
    assert_eq!(p.ports.psid(), 167);
    assert_eq!(p.ports.psid_len(), 8);
    assert_eq!(p.ports.psid_offset(), 4);
    assert_eq!(p.ports.count(), 240);
    assert_eq!(p.ports.port(0), Some(6768));
    assert_eq!(p.ports.ports().next(), Some(6768));
    assert_eq!(p.ports.ranges().next(), Some(6768..=6783));
    assert_eq!(p.ports.ranges().count(), 15);
    assert_eq!(p.end_user_prefix, v6p("2001:db8:42:a700::/56"));
    assert_eq!(p.br_address, v6("2001:db8:ffff::1"));
    assert_eq!(p.ce_address, v6("2001:db8:42:a700:0:c000:242:a7"));
}

#[test]
fn study_rule_ports_and_slots() {
    let p = compute(
        &study_rule(CeAddressFormat::Rfc7597),
        &v6p("2001:db8:42:a700::/56"),
    )
    .unwrap();
    let ports: Vec<u16> = p.ports.ports().collect();
    assert_eq!(ports.len(), 240);
    for (slot, &port) in ports.iter().enumerate() {
        let (a, j) = (slot as u32 / 16 + 1, slot as u32 % 16);
        assert_eq!(u32::from(port), a * 4096 + 167 * 16 + j);
        assert_eq!(p.ports.slot(port), Some(slot as u32));
        assert_eq!(p.ports.port(slot as u32), Some(port));
        assert_eq!(
            slot as u32,
            ((u32::from(port) >> 12) - 1) * 16 + (u32::from(port) & 0xF)
        );
    }
    // 別の契約者（PSID 168。testbed の BR_EXTRA_CE_PREFIXES）のポートは自分のものではない
    let other = compute(
        &study_rule(CeAddressFormat::Rfc7597),
        &v6p("2001:db8:42:a800::/56"),
    )
    .unwrap();
    assert_eq!(other.ipv4, p.ipv4);
    assert_eq!(other.ports.psid(), 168);
    for port in other.ports.ports() {
        assert!(!p.ports.contains(port));
        assert_eq!(p.ports.slot(port), None);
    }
    assert!(!p.ports.contains(167 * 16)); // A = 0
    assert!(!p.ports.contains(443));
}

#[test]
fn ce_address_formats() {
    let prefix = v6p("2001:db8:42:a700::/56");
    let rfc = compute(&study_rule(CeAddressFormat::Rfc7597), &prefix).unwrap();
    let draft = compute(&study_rule(CeAddressFormat::Draft03), &prefix).unwrap();
    // testbed/README.md と mapcalc.py の出力
    assert_eq!(rfc.ce_address, v6("2001:db8:42:a700:0:c000:242:a7"));
    assert_eq!(draft.ce_address, v6("2001:db8:42:a700:c0:2:4200:a700"));
    // 形式が違っても、CE アドレス以外は同じ
    assert_eq!(rfc.ipv4, draft.ipv4);
    assert_eq!(rfc.ports, draft.ports);

    assert_eq!("rfc7597".parse(), Ok(CeAddressFormat::Rfc7597));
    assert_eq!("draft03".parse(), Ok(CeAddressFormat::Draft03));
    assert_eq!(
        "RFC7597".parse::<CeAddressFormat>(),
        Err(MapError::UnknownCeAddressFormat)
    );
    assert_eq!(
        "legacymap".parse::<CeAddressFormat>(),
        Err(MapError::UnknownCeAddressFormat)
    );
    assert_eq!(CeAddressFormat::Draft03.to_string(), "draft03");
}

#[test]
fn longer_received_prefix_uses_leading_bits() {
    let r = study_rule(CeAddressFormat::Rfc7597);
    let base = compute(&r, &v6p("2001:db8:42:a700::/56")).unwrap();
    // /56 が必要なルールに /60・/64 を受け取った場合。サブネットの部分は CE アドレスに入れない
    for s in [
        "2001:db8:42:a7f0::/60",
        "2001:db8:42:a7ff::/64",
        "2001:db8:42:a700::/64",
    ] {
        assert_eq!(compute(&r, &v6p(s)).unwrap(), base, "{s}");
    }
}

#[test]
fn prefix_errors() {
    let r = study_rule(CeAddressFormat::Rfc7597);
    assert_eq!(
        compute(&r, &v6p("2001:db8:100::/56")),
        Err(MapError::PrefixNotInRule)
    );
    assert_eq!(
        compute(&r, &v6p("2001:db8::/32")),
        Err(MapError::PrefixNotInRule)
    );
    assert_eq!(
        compute(&r, &v6p("2001:db8:42::/48")),
        Err(MapError::PrefixTooShort {
            len: 48,
            required: 56
        })
    );
    assert_eq!(
        compute(&r, &v6p("2001:db8::/40")),
        Err(MapError::PrefixTooShort {
            len: 40,
            required: 56
        })
    );
    assert_eq!(
        compute(&r, &v6p("2001:db8:42:a600::/55")),
        Err(MapError::PrefixTooShort {
            len: 55,
            required: 56
        })
    );
}

#[test]
fn rule_validation_errors() {
    let fmt = CeAddressFormat::Rfc7597;
    let prefix = v6p("2001:db8:42:a700::/56");

    // ルール長 + EA ビット長 が 64 を超える
    let r = rule("2001:db8::/56", "192.0.2.0/24", 16, 4, fmt);
    assert_eq!(
        r.validate(),
        Err(MapError::EndUserPrefixTooLong {
            rule_len: 56,
            ea_bits: 16
        })
    );
    assert_eq!(
        compute(&r, &prefix),
        Err(MapError::EndUserPrefixTooLong {
            rule_len: 56,
            ea_bits: 16
        })
    );
    let r = rule("2001:db8::/40", "192.0.2.0/24", 255, 4, fmt);
    assert_eq!(
        r.validate(),
        Err(MapError::EndUserPrefixTooLong {
            rule_len: 40,
            ea_bits: 255
        })
    );

    // EA ビット長が IPv4 サフィックス長より短い（IPv4 プレフィックスの割り当て）
    let r = rule("2001:db8::/40", "192.0.2.0/24", 4, 4, fmt);
    assert_eq!(
        r.validate(),
        Err(MapError::Ipv4PrefixAssignmentUnsupported {
            ea_bits: 4,
            ipv4_suffix_bits: 8
        })
    );

    // PSID オフセット + PSID 長 が 16 を超える（k = 8、a = 9）
    let r = rule("2001:db8::/40", "192.0.2.0/24", 16, 9, fmt);
    assert_eq!(
        r.validate(),
        Err(MapError::PortSet(PortSetError::BitsExceedPort {
            psid_offset: 9,
            psid_len: 8
        }))
    );
    // PSID 長そのものが 16 を超える（k = 17）
    let r = rule("2001:db8::/32", "192.0.2.0/24", 25, 0, fmt);
    assert_eq!(
        r.validate(),
        Err(MapError::PortSet(PortSetError::BitsExceedPort {
            psid_offset: 0,
            psid_len: 17
        }))
    );

    // 正常なルール
    let r = study_rule(fmt);
    assert_eq!(r.validate(), Ok(()));
    assert_eq!(r.end_user_prefix_len(), Ok(56));
    assert_eq!(r.psid_len(), Ok(8));
}

#[test]
fn psid_len_zero_no_port_sharing() {
    // EA ビットがすべて IPv4 サフィックス（k = 0）。A = 0 の 0〜4095 以外をすべて使う
    let r = rule(
        "2001:db8::/48",
        "203.0.113.0/24",
        8,
        4,
        CeAddressFormat::Rfc7597,
    );
    let p = compute(&r, &v6p("2001:db8:0:a00::/56")).unwrap();
    assert_eq!(p.ipv4, Ipv4Addr::new(203, 0, 113, 10));
    assert_eq!(p.ports.psid(), 0);
    assert_eq!(p.ports.psid_len(), 0);
    assert_eq!(p.ports.count(), 61440);
    assert_eq!(p.ports.port(0), Some(4096));
    assert!(!p.ports.contains(4095));
    assert!(p.ports.contains(65535));
    assert_eq!(p.ce_address, v6("2001:db8:0:a00:0:cb00:710a:0"));
}

#[test]
fn psid_offset_zero() {
    // a = 0：A の欄が無く、ブロックは 1 つ。0〜1023 を含む PSID もそのまま計算する
    let r = rule(
        "2001:db8::/40",
        "192.0.2.0/24",
        16,
        0,
        CeAddressFormat::Rfc7597,
    );
    let p = compute(&r, &v6p("2001:db8:42:a700::/56")).unwrap();
    assert_eq!(p.ports.count(), 256);
    assert_eq!(
        p.ports.ranges().collect::<Vec<_>>(),
        vec![167 * 256..=167 * 256 + 255]
    );
    assert_eq!(p.ports.slot(167 * 256 + 5), Some(5));
}

#[test]
fn ea_bits_zero_with_explicit_psid() {
    // EA ビット長 0、IPv4 は /32。PSID は設定で与える（RFC 7597 5.2 節）
    let mut r = rule(
        "2001:db8:42:a700::/56",
        "192.0.2.66/32",
        0,
        4,
        CeAddressFormat::Rfc7597,
    );
    r.explicit_psid = Some(ExplicitPsid { len: 8, psid: 167 });
    assert_eq!(r.psid_len(), Ok(8));
    let p = compute(&r, &v6p("2001:db8:42:a700::/56")).unwrap();
    assert_eq!(p.ipv4, Ipv4Addr::new(192, 0, 2, 66));
    assert_eq!(p.ea, 0);
    assert_eq!(p.ports.psid(), 167);
    assert_eq!(p.ports.count(), 240);
    assert_eq!(p.ce_address, v6("2001:db8:42:a700:0:c000:242:a7"));

    // PSID を与えなければ、ポートを共有しない設定として計算する
    r.explicit_psid = None;
    let p = compute(&r, &v6p("2001:db8:42:a700::/56")).unwrap();
    assert_eq!(p.ports.psid_len(), 0);
    assert_eq!(p.ports.count(), 61440);
}

#[test]
fn explicit_psid_errors() {
    // EA ビットから PSID が決まるルールに、PSID を重ねて指定している
    let mut r = study_rule(CeAddressFormat::Rfc7597);
    r.explicit_psid = Some(ExplicitPsid { len: 8, psid: 167 });
    assert_eq!(
        r.validate(),
        Err(MapError::ExplicitPsidConflict {
            derived_psid_len: 8
        })
    );

    let mut r = rule(
        "2001:db8:42:a700::/56",
        "192.0.2.66/32",
        0,
        4,
        CeAddressFormat::Rfc7597,
    );
    r.explicit_psid = Some(ExplicitPsid { len: 8, psid: 256 });
    assert_eq!(
        r.validate(),
        Err(MapError::PortSet(PortSetError::PsidOutOfRange {
            psid: 256,
            psid_len: 8
        }))
    );
    r.explicit_psid = Some(ExplicitPsid { len: 13, psid: 1 });
    assert_eq!(
        r.validate(),
        Err(MapError::PortSet(PortSetError::BitsExceedPort {
            psid_offset: 4,
            psid_len: 13
        }))
    );
}

#[test]
fn extreme_lengths_do_not_panic() {
    // ルール長 0・EA 0、ルール長 64・EA 0、EA 48（IPv4 /0、k = 16）など、シフト量が境界になる組み合わせ。
    // ::/0 と 0.0.0.0/0 は境界の確認のためだけに使う（実在のルールを表す値ではない）
    let fmt = CeAddressFormat::Draft03;
    let r = rule("::/0", "192.0.2.1/32", 0, 0, fmt);
    let p = compute(&r, &v6p("2001:db8::/32")).unwrap();
    assert_eq!(p.end_user_prefix, v6p("::/0"));
    assert_eq!(p.ports.count(), 65536);

    let r = rule("2001:db8:0:1::/64", "192.0.2.1/32", 0, 4, fmt);
    let p = compute(&r, &v6p("2001:db8:0:1::/64")).unwrap();
    assert_eq!(p.ipv4, Ipv4Addr::new(192, 0, 2, 1));

    // k = 16（1 ポート）
    let r = rule("2001:db8::/32", "192.0.2.0/24", 24, 0, fmt);
    let p = compute(&r, &v6p("2001:db8:4200:a700::/56")).unwrap();
    assert_eq!(p.ipv4, Ipv4Addr::new(192, 0, 2, 66));
    assert_eq!(p.ports.psid(), 167);
    assert_eq!(p.ports.count(), 1);

    let r = rule("::/0", "0.0.0.0/0", 48, 0, fmt);
    let p = compute(&r, &v6p("c000:242:a7::/48")).unwrap();
    assert_eq!(p.ipv4, Ipv4Addr::new(192, 0, 2, 66));
    assert_eq!(p.ea, 0xc000_0242_00a7);
}

#[test]
fn longest_match_selection() {
    let fmt = CeAddressFormat::Rfc7597;
    let rules = vec![
        rule("2001:db8::/32", "203.0.113.0/24", 16, 4, fmt),
        rule("2001:db8::/40", "192.0.2.0/24", 16, 4, fmt),
        rule("2001:db8:100::/40", "198.51.100.0/24", 16, 4, fmt),
    ];
    // /32 と /40 の両方に含まれる → /40 を選ぶ
    let prefix = v6p("2001:db8:42:a700::/56");
    assert_eq!(select_rule(&rules, &prefix).unwrap(), &rules[1]);
    assert_eq!(
        resolve(&rules, &prefix).unwrap().ipv4,
        Ipv4Addr::new(192, 0, 2, 66)
    );
    // 並び順を変えても同じ
    let reversed: Vec<_> = rules.iter().rev().cloned().collect();
    assert_eq!(select_rule(&reversed, &prefix).unwrap(), &rules[1]);

    let p = resolve(&rules, &v6p("2001:db8:142:a700::/56")).unwrap();
    assert_eq!(p.ipv4, Ipv4Addr::new(198, 51, 100, 66));

    // /32 にだけ含まれる
    let p = resolve(&rules, &v6p("2001:db8:ab42:a700::/56")).unwrap();
    assert_eq!(p.ipv4, Ipv4Addr::new(203, 0, 113, 0xab));
    assert_eq!(p.ports.psid(), 0x42);
    assert_eq!(p.end_user_prefix, v6p("2001:db8:ab42::/48"));

    // どのルールにも含まれない
    assert_eq!(
        resolve(&rules, &v6p("2001:db9::/56")),
        Err(MapError::NoMatchingRule)
    );
    assert_eq!(resolve(&[], &prefix), Err(MapError::NoMatchingRule));
    // ルールより短いプレフィックスは「含まれる」に当たらない
    assert_eq!(
        resolve(&rules, &v6p("2001::/16")),
        Err(MapError::NoMatchingRule)
    );

    // 最長一致のルールで計算できない場合は、短いルールで再試行しない
    assert_eq!(
        resolve(&rules, &v6p("2001:db8:42::/48")),
        Err(MapError::PrefixTooShort {
            len: 48,
            required: 56
        })
    );

    // 同じプレフィックスのルールが重複していれば、先に書かれたものを選ぶ
    let dup = vec![
        rules[1].clone(),
        rule("2001:db8::/40", "198.51.100.0/24", 16, 4, fmt),
    ];
    assert_eq!(select_rule(&dup, &prefix).unwrap(), &dup[0]);
}

#[test]
fn errors_display_and_source() {
    use std::error::Error;
    let e = MapError::PortSet(PortSetError::BitsExceedPort {
        psid_offset: 9,
        psid_len: 8,
    });
    assert!(e.source().is_some());
    assert!(MapError::NoMatchingRule.source().is_none());
    for e in [
        e,
        MapError::PrefixSyntax,
        MapError::HostBitsSet,
        MapError::PrefixTooShort {
            len: 48,
            required: 56,
        },
        MapError::EndUserPrefixTooLong {
            rule_len: 56,
            ea_bits: 16,
        },
    ] {
        assert!(!e.to_string().is_empty());
    }
}

/// 1 契約の観測値に合うルールが 2 通りある場合（広いルールと狭いルール）の動作。
///
/// 狭いルール：IPv6 /40 → IPv4 /24、EA 16 ビット。広いルール：IPv6 /32 → IPv4 /16、EA 24 ビット。
/// 広いルールは、IPv6 の 33〜40 ビット目を IPv4 の 17〜24 ビット目として読む。観測したプレフィックスで
/// この 8 ビットが IPv4 と一致していると、どちらのルールでも同じ IPv4・PSID・CE アドレスになり、
/// 1 契約の観測では区別できない。
#[test]
fn nested_rule_candidates() {
    for fmt in [CeAddressFormat::Draft03, CeAddressFormat::Rfc7597] {
        let narrow = rule("2001:db8:200::/40", "192.0.2.0/24", 16, 4, fmt);
        let wide = rule("2001:db8::/32", "192.0.0.0/16", 24, 4, fmt);

        // 観測したプレフィックス（狭いルールの中）：どちらのルールでも結果は同じ。違うのは EA ビットの値だけ
        let observed = v6p("2001:db8:242:a700::/56");
        let n = compute(&narrow, &observed).unwrap();
        let w = compute(&wide, &observed).unwrap();
        assert_eq!(n.ipv4, Ipv4Addr::new(192, 0, 2, 66));
        assert_eq!(n.ports.psid(), 167);
        assert_eq!((n.ea, w.ea), (0x42a7, 0x0242a7));
        assert_eq!(
            (
                n.ipv4,
                n.ce_address,
                n.end_user_prefix,
                n.ports,
                n.br_address
            ),
            (
                w.ipv4,
                w.ce_address,
                w.end_user_prefix,
                w.ports,
                w.br_address
            )
        );
        // 両方を並べると最長一致で狭いルールが選ばれる。結果は同じ
        let both = [wide.clone(), narrow.clone()];
        assert_eq!(select_rule(&both, &observed).unwrap(), &narrow);
        assert_eq!(resolve(&both, &observed).unwrap(), n);

        // 同じ狭いルールの中の別のプレフィックス：どちらのルールでも同じ
        let sibling = v6p("2001:db8:2c8:1f00::/56");
        let n2 = compute(&narrow, &sibling).unwrap();
        let w2 = compute(&wide, &sibling).unwrap();
        assert_eq!(n2.ipv4, Ipv4Addr::new(192, 0, 2, 200));
        assert_eq!(
            (n2.ipv4, n2.ce_address, n2.ports),
            (w2.ipv4, w2.ce_address, w2.ports)
        );

        // 狭いルールの外で、広いルールの中のプレフィックス：
        // 狭いルールだけなら計算できない（エラーで止まる）
        let outside = v6p("2001:db8:342:a700::/56");
        assert_eq!(compute(&narrow, &outside), Err(MapError::PrefixNotInRule));
        assert_eq!(
            resolve(std::slice::from_ref(&narrow), &outside),
            Err(MapError::NoMatchingRule)
        );
        // 広いルールでは計算できる。両方を並べても広いルールが使われる（広いルールだけを書いたのと同じ）。
        // この値が正しいのは、実際のルールが広いルールだった場合だけ
        let w3 = compute(&wide, &outside).unwrap();
        assert_eq!(w3.ipv4, Ipv4Addr::new(192, 0, 3, 66));
        assert_eq!(w3.ports.psid(), 167);
        assert_eq!(resolve(&both, &outside).unwrap(), w3);
    }
}

// ---- LAN 側に割り当てる /64（ネイティブ IPv6） ----

#[test]
fn lan_subnet_of_study_prefix() {
    // 学習用の例：/56 の番号 1 の /64
    let p: Ipv6Prefix = "2001:db8:42:a700::/56".parse().unwrap();
    let s = mapex_core::lan_subnet(&p, 1).unwrap();
    assert_eq!(s.to_string(), "2001:db8:42:a701::/64");
    assert_eq!(
        mapex_core::lan_router_address(&s).to_string(),
        "2001:db8:42:a701::1"
    );
    // 番号は /56 では 1〜255
    assert_eq!(
        mapex_core::lan_subnet(&p, 255).unwrap().to_string(),
        "2001:db8:42:a7ff::/64"
    );
}

#[test]
fn lan_subnet_zero_and_out_of_range() {
    let p: Ipv6Prefix = "2001:db8:42:a700::/56".parse().unwrap();
    // 番号 0 は CE アドレスが使う /64
    // 番号 0 は、CE アドレスが入る /64（計算はできる。使うかどうかは設定の側が決める）
    assert_eq!(
        mapex_core::lan_subnet(&p, 0).unwrap().to_string(),
        "2001:db8:42:a700::/64"
    );
    assert_eq!(
        mapex_core::lan_subnet(&p, 256),
        Err(MapError::LanSubnetOutOfRange { id: 256, max: 255 })
    );
    // /60 では 1〜15
    let p60: Ipv6Prefix = "2001:db8:42:a700::/60".parse().unwrap();
    assert_eq!(
        mapex_core::lan_subnet(&p60, 15).unwrap().to_string(),
        "2001:db8:42:a70f::/64"
    );
    assert_eq!(
        mapex_core::lan_subnet(&p60, 16),
        Err(MapError::LanSubnetOutOfRange { id: 16, max: 15 })
    );
    // /48 では 1〜65535。上位の番号も使える
    let p48: Ipv6Prefix = "2001:db8:42::/48".parse().unwrap();
    assert_eq!(
        mapex_core::lan_subnet(&p48, 0xa701).unwrap().to_string(),
        "2001:db8:42:a701::/64"
    );
}

#[test]
fn lan_subnet_needs_prefix_shorter_than_64() {
    // /64 以上では、割り当てる /64 が無い
    for text in ["2001:db8:42:a700::/64", "2001:db8:42:a700::/72"] {
        let p: Ipv6Prefix = text.parse().unwrap();
        assert_eq!(
            mapex_core::lan_subnet(&p, 1),
            Err(MapError::LanSubnetNoRoom { len: p.len() })
        );
    }
}

#[test]
fn lan_subnet_does_not_contain_ce_address() {
    // 学習用の例の CE アドレスは、番号 0 の /64 の中にある。番号 1 以降とは重ならない
    let p: Ipv6Prefix = "2001:db8:42:a700::/56".parse().unwrap();
    let ce: std::net::Ipv6Addr = "2001:db8:42:a700:c0:2:4200:a700".parse().unwrap();
    let ce = Ipv6Prefix::new(ce, 128).unwrap();
    for id in [1, 2, 255] {
        assert!(!mapex_core::lan_subnet(&p, id).unwrap().contains(&ce));
    }
}
