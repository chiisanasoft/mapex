//! 通知するイベントの判定（`mapex run`）。
//!
//! `mapex run` が自分で判定できるイベントを、journald の優先度つきの 1 行として記録する。
//! `[syslog]` を有効にしていれば、ホストの rsyslog がその行を転送する（転送の下限の既定は notice）。
//!
//! - NAT のポートの使い回しが始まった（warning。プロトコルごと）
//! - NAT の割り当てができず、新しい通信を破棄した（warning。プロトコルごと）
//! - WAN・LAN の IF のリンクダウン（WAN は crit、LAN は warning）と復旧（notice）
//!
//! 行には、契約者固有の値（アドレス、ポート、プレフィックス）を入れない。入れるのは、プロトコル、件数、IF 名だけ。
//! 同じイベントは [`SUPPRESS`]（5 分）に 1 回にまとめる。
//!
//! この module は判定だけを行い（入力はカウンターとリンクの状態、出力は記録する行）、マップと IF は読まない。

use std::time::{Duration, Instant};

use crate::mgmtsvc::Level;

/// 同じイベントをまとめる間隔。
pub const SUPPRESS: Duration = Duration::from_secs(300);
/// 起動の直後、リンクの変化を記録しない時間（XDP を載せるときに、リンクが数秒落ちるため）。
pub const LINK_GRACE: Duration = Duration::from_secs(30);

const PROTOS: [&str; 3] = ["TCP", "UDP", "ICMP"];

/// カウンターの読み取り値（起動からの累計。TCP・UDP・ICMP の順）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// 使い回しで割り当てた通信の数（`lan_new_shared_<proto>`）
    pub new_shared: [u64; 3],
    /// 割り当てられずに破棄したパケットの数（`lan_drop_full_<proto>`）
    pub drop_full: [u64; 3],
    /// 割り当てのやり直しが上限を超えて破棄したパケットの数（`lan_drop_race`。プロトコルの区別は無い）。
    /// 片付けの途中の slot があるあいだに満杯であふれた通信は、`lan_drop_full_<proto>` ではなくここに数える
    pub drop_race: u64,
}

/// 監視する IF。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// 役割（"WAN"・"LAN"）
    pub role: &'static str,
    pub iface: String,
    /// 落ちたときの優先度
    pub down_level: Level,
}

#[derive(Debug)]
struct LinkState {
    link: Link,
    /// 最後に見た状態（None はまだ見ていない）
    up: Option<bool>,
    /// 落ちたことを記録した時刻（抑制の基準）
    notified: Option<Instant>,
    /// 落ちたことを記録していて、復旧をまだ記録していない
    down_reported: bool,
}

#[derive(Debug, Default, Clone, Copy)]
struct ProtoState {
    /// 使い回しが続いている（最後に増えた時刻）。[`SUPPRESS`] のあいだ増えなければ、終わったとみなす
    sharing_since: Option<Instant>,
    /// 破棄を最後に記録した時刻
    full_notified: Option<Instant>,
    /// 記録していない破棄の数（抑制のあいだの分）
    full_pending: u64,
}

/// イベントの判定の状態。
#[derive(Debug)]
pub struct Watch {
    started: Instant,
    last: Option<Counters>,
    protos: [ProtoState; 3],
    /// やり直しの上限での破棄を最後に記録した時刻と、記録していない数
    race_notified: Option<Instant>,
    race_pending: u64,
    links: Vec<LinkState>,
}

/// 記録する 1 行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub level: Level,
    pub text: String,
}

impl Watch {
    pub fn new(now: Instant, links: Vec<Link>) -> Self {
        Self {
            started: now,
            last: None,
            protos: [ProtoState::default(); 3],
            race_notified: None,
            race_pending: 0,
            links: links
                .into_iter()
                .map(|link| LinkState {
                    link,
                    up: None,
                    notified: None,
                    down_reported: false,
                })
                .collect(),
        }
    }

    /// NAT 表を消した（プレフィックスの変更、回線の切り替え）。使い回しの状態を最初に戻す。
    pub fn nat_cleared(&mut self) {
        for p in &mut self.protos {
            p.sharing_since = None;
        }
    }

    /// カウンターの読み取り値から、記録するイベントを返す。
    pub fn counters(&mut self, now: Instant, c: Counters) -> Vec<Event> {
        let mut events = Vec::new();
        // 最初の読み取りは基準にするだけ（0 からの差にすると、起動し直しの前の分を数えることは無いが、そろえる）
        let last = self.last.replace(c).unwrap_or(c);
        for (i, name) in PROTOS.iter().enumerate() {
            let p = &mut self.protos[i];
            if p.sharing_since
                .is_some_and(|t| now.duration_since(t) >= SUPPRESS)
            {
                p.sharing_since = None;
            }
            if c.new_shared[i] > last.new_shared[i] {
                if p.sharing_since.is_none() {
                    events.push(Event {
                        level: Level::Warning,
                        text: format!(
                            "警告：NAT の外側ポートの空きが無くなり、ポートの使い回しが始まった（{name}）"
                        ),
                    });
                }
                p.sharing_since = Some(now);
            }
            p.full_pending += c.drop_full[i].saturating_sub(last.drop_full[i]);
            if p.full_pending > 0
                && p.full_notified
                    .is_none_or(|t| now.duration_since(t) >= SUPPRESS)
            {
                events.push(Event {
                    level: Level::Warning,
                    text: format!(
                        "警告：NAT の外側ポートを割り当てられず、新しい通信のパケットを破棄した（{name}。{} 個）",
                        p.full_pending
                    ),
                });
                p.full_notified = Some(now);
                p.full_pending = 0;
            }
        }
        self.race_pending += c.drop_race.saturating_sub(last.drop_race);
        if self.race_pending > 0
            && self
                .race_notified
                .is_none_or(|t| now.duration_since(t) >= SUPPRESS)
        {
            events.push(Event {
                level: Level::Warning,
                text: format!(
                    "警告：NAT の割り当てのやり直しが上限を超え、新しい通信のパケットを破棄した（{} 個。片付けの途中の外側ポートと満杯が重なった場合を含む）",
                    self.race_pending
                ),
            });
            self.race_notified = Some(now);
            self.race_pending = 0;
        }
        events
    }

    /// リンクの状態（`Watch::new` に渡した順）から、記録するイベントを返す。
    pub fn links(&mut self, now: Instant, up: &[bool]) -> Vec<Event> {
        let mut events = Vec::new();
        if now.duration_since(self.started) < LINK_GRACE {
            return events;
        }
        for (state, &up) in self.links.iter_mut().zip(up) {
            // 起動の後の最初の状態：上がっていれば何も記録しない。落ちていれば、落ちたものとして扱う
            let was = state.up.replace(up);
            let (role, iface) = (state.link.role, &state.link.iface);
            let _ = was;
            // 落ちている：まだ記録していなければ記録する。短い間隔で繰り返す場合は、抑制の間隔が過ぎるまで
            // 記録しない（過ぎた時点でまだ落ちていれば、そこで記録する）
            if !up {
                if !state.down_reported
                    && state
                        .notified
                        .is_none_or(|t| now.duration_since(t) >= SUPPRESS)
                {
                    events.push(Event {
                        level: state.link.down_level,
                        text: format!("警告：{role} の IF（{iface}）のリンクが落ちた"),
                    });
                    state.notified = Some(now);
                    state.down_reported = true;
                }
            } else if state.down_reported {
                events.push(Event {
                    level: Level::Notice,
                    text: format!("{role} の IF（{iface}）のリンクが復旧した"),
                });
                state.down_reported = false;
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch(t0: Instant) -> Watch {
        Watch::new(
            t0,
            vec![
                Link {
                    role: "WAN",
                    iface: "wan0".into(),
                    down_level: Level::Crit,
                },
                Link {
                    role: "LAN",
                    iface: "lan0".into(),
                    down_level: Level::Warning,
                },
            ],
        )
    }

    fn c(shared_udp: u64, full_udp: u64) -> Counters {
        Counters {
            new_shared: [0, shared_udp, 0],
            drop_full: [0, full_udp, 0],
            drop_race: 0,
        }
    }

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn sharing_start_is_reported_once_while_it_continues() {
        let t0 = Instant::now();
        let mut w = watch(t0);
        // 最初の読み取りは基準
        assert!(w.counters(t0, c(5, 0)).is_empty());
        assert!(w.counters(t0 + S, c(5, 0)).is_empty());
        let e = w.counters(t0 + 2 * S, c(6, 0));
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].level, Level::Warning);
        assert!(e[0].text.contains("使い回しが始まった（UDP）"));
        // 続いているあいだは記録しない（増えるたびに、終わりの判定が延びる）
        assert!(w.counters(t0 + 200 * S, c(9, 0)).is_empty());
        assert!(w.counters(t0 + 450 * S, c(12, 0)).is_empty());
        // 5 分のあいだ増えなければ終わり。次に増えたら、また記録する
        assert!(w.counters(t0 + 760 * S, c(12, 0)).is_empty());
        assert_eq!(w.counters(t0 + 761 * S, c(13, 0)).len(), 1);
        // NAT 表を消した後は、すぐに記録する
        w.nat_cleared();
        assert_eq!(w.counters(t0 + 762 * S, c(14, 0)).len(), 1);
    }

    #[test]
    fn drops_are_reported_with_the_count_and_suppressed() {
        let t0 = Instant::now();
        let mut w = watch(t0);
        assert!(w.counters(t0, c(0, 100)).is_empty());
        let e = w.counters(t0 + S, c(0, 103));
        assert_eq!(e.len(), 1);
        assert!(e[0].text.contains("破棄した（UDP。3 個）"), "{}", e[0].text);
        // 5 分のあいだは、数えるだけ
        assert!(w.counters(t0 + 100 * S, c(0, 110)).is_empty());
        assert!(w.counters(t0 + 200 * S, c(0, 120)).is_empty());
        // 5 分を過ぎたら、まとめて 1 行（増えていなくても、数えた分を出す）
        let e = w.counters(t0 + 301 * S, c(0, 120));
        assert_eq!(e.len(), 1);
        assert!(e[0].text.contains("17 個"), "{}", e[0].text);
        assert!(w.counters(t0 + 700 * S, c(0, 120)).is_empty());
        // プロトコルごとに判定する
        let both = Counters {
            new_shared: [1, 0, 0],
            drop_full: [0, 121, 4],
            drop_race: 0,
        };
        let texts: Vec<String> = w
            .counters(t0 + 701 * S, both)
            .into_iter()
            .map(|e| e.text)
            .collect();
        assert_eq!(texts.len(), 3, "{texts:?}");
        assert!(
            texts[0].contains("（TCP）")
                && texts[1].contains("UDP。1 個")
                && texts[2].contains("ICMP。4 個")
        );
    }

    #[test]
    fn link_events() {
        let t0 = Instant::now();
        let mut w = watch(t0);
        // 起動の直後（XDP を載せるときのリンク断）は記録しない
        assert!(w.links(t0 + S, &[false, false]).is_empty());
        assert!(w.links(t0 + 20 * S, &[true, true]).is_empty());
        let t = t0 + LINK_GRACE;
        assert!(w.links(t, &[true, true]).is_empty());
        // WAN は crit、LAN は warning
        let e = w.links(t + S, &[false, false]);
        assert_eq!(e.len(), 2);
        assert_eq!((e[0].level, e[1].level), (Level::Crit, Level::Warning));
        assert!(e[0].text.contains("WAN の IF（wan0）のリンクが落ちた"));
        assert!(w.links(t + 2 * S, &[false, false]).is_empty());
        // 復旧は notice
        let e = w.links(t + 3 * S, &[true, false]);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].level, Level::Notice);
        assert!(e[0].text.contains("WAN の IF（wan0）のリンクが復旧した"));
        // 5 分のうちの 2 回目のリンクダウンは記録しない（復旧も記録しない）
        assert!(w.links(t + 10 * S, &[false, false]).is_empty());
        assert!(w.links(t + 11 * S, &[true, false]).is_empty());
        // 5 分を過ぎたら、また記録する
        assert_eq!(w.links(t + 400 * S, &[false, false]).len(), 1);
        // LAN は落ちたままだったので、復旧を記録する
        let e = w.links(t + 401 * S, &[true, true]);
        assert_eq!(e.len(), 2);
    }

    #[test]
    fn race_drops_are_reported_with_the_same_suppression() {
        let t0 = Instant::now();
        let mut w = watch(t0);
        let r = |n: u64| Counters {
            drop_race: n,
            ..Counters::default()
        };
        assert!(w.counters(t0, r(7)).is_empty());
        let e = w.counters(t0 + S, r(26));
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].level, Level::Warning);
        assert!(
            e[0].text.contains("やり直し") && e[0].text.contains("19 個"),
            "{}",
            e[0].text
        );
        // 5 分のあいだはまとめる
        assert!(w.counters(t0 + 2 * S, r(30)).is_empty());
        assert!(w.counters(t0 + 300 * S, r(31)).is_empty());
        let e = w.counters(t0 + 301 * S, r(31));
        assert!(e.len() == 1 && e[0].text.contains("5 個"), "{e:?}");
        // 満杯の破棄とは別に数える
        let both = Counters {
            drop_full: [0, 3, 0],
            drop_race: 40,
            ..Counters::default()
        };
        let e = w.counters(t0 + 700 * S, both);
        assert_eq!(e.len(), 2);
    }

    #[test]
    fn suppressed_link_down_is_reported_when_the_interval_ends() {
        let t0 = Instant::now();
        let mut w = watch(t0);
        let t = t0 + LINK_GRACE;
        assert_eq!(w.links(t, &[false, true]).len(), 1);
        assert_eq!(w.links(t + S, &[true, true]).len(), 1);
        // 5 分のうちにもう一度落ちて、そのまま：その時点では記録しない
        assert!(w.links(t + 10 * S, &[false, true]).is_empty());
        assert!(w.links(t + 299 * S, &[false, true]).is_empty());
        // 抑制の間隔が過ぎた時点でまだ落ちていれば、記録する（復旧も記録する）
        let e = w.links(t + 300 * S, &[false, true]);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].level, Level::Crit);
        assert!(w.links(t + 301 * S, &[false, true]).is_empty());
        let e = w.links(t + 302 * S, &[true, true]);
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].level, Level::Notice);
    }

    #[test]
    fn link_down_from_the_start_is_reported_after_the_grace() {
        let t0 = Instant::now();
        let mut w = watch(t0);
        assert!(w.links(t0 + S, &[true, false]).is_empty());
        let e = w.links(t0 + LINK_GRACE, &[true, false]);
        assert_eq!(e.len(), 1);
        assert!(e[0].text.contains("LAN の IF（lan0）"));
    }

    #[test]
    fn lines_have_no_addresses() {
        let t0 = Instant::now();
        let mut w = watch(t0);
        w.counters(t0, c(0, 0));
        let mut lines = w.counters(t0 + S, c(1, 1));
        lines.extend(w.links(t0 + LINK_GRACE, &[false, false]));
        assert_eq!(lines.len(), 4);
        for e in lines {
            assert!(!e.text.contains('.') && !e.text.contains(':'), "{}", e.text);
        }
    }
}
