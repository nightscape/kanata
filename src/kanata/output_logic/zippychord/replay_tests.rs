//! Replays a `KANATA_ZIPPY_LOG` (`ZIPPY_REPLAY_LOG`) on the config `ZIPPY_REAL_CFG`.
//!
//! The log is a keylogger's output: these tests print aggregate counts only.

use super::*;
use std::collections::{BTreeMap, HashMap as StdHashMap};

/// Presses after an activation in which a backspace counts as a correction.
const CORRECTION_PRESSES: usize = 5;
const FORCED_RESET_MS: u64 = 10_050;

struct Event {
    at: u64,
    osc: OsCode,
    is_press: bool,
    recorded_state: String,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct Fired {
    /// Index of the last event before it.
    after: usize,
    at: u64,
    keys: Vec<u16>,
    output: String,
}

struct Segment {
    events: Vec<Event>,
    recorded: Vec<Fired>,
}

fn load_log() -> Vec<Segment> {
    let path = std::env::var("ZIPPY_REPLAY_LOG").expect("set ZIPPY_REPLAY_LOG to a zippy log");
    let names: StdHashMap<String, OsCode> = (0..0x2ff)
        .filter_map(OsCode::from_u16)
        .map(|o| (zlog_key(o), o))
        .collect();
    let mut segments = Vec::new();
    for line in std::fs::read_to_string(path).expect("readable log").lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let at = f[0].parse::<f64>().expect("timestamp") as u64;
        if f[1] == "start" {
            segments.push(Segment {
                events: vec![],
                recorded: vec![],
            });
            continue;
        }
        let seg = segments.last_mut().expect("log begins with start");
        match f[1] {
            "P" | "R" => seg.events.push(Event {
                at,
                osc: names[f[2]],
                is_press: f[1] == "P",
                recorded_state: f[3].to_string(),
            }),
            "A" => seg.recorded.push(Fired {
                after: seg.events.len() - 1,
                at,
                keys: f[2].split(' ').map(|k| names[k].into()).collect(),
                output: f[3].to_string(),
            }),
            other => panic!("unknown event {other}"),
        }
    }
    segments
}

/// Event ranges from the first press with no key held to the last release.
fn gestures(seg: &Segment) -> Vec<std::ops::Range<usize>> {
    let mut held = Vec::new();
    let mut start = 0;
    let mut out = Vec::new();
    for (i, e) in seg.events.iter().enumerate() {
        held.retain(|&k| k != e.osc);
        if e.is_press {
            held.push(e.osc);
        }
        if held.is_empty() {
            out.push(start..i + 1);
            start = i + 1;
        }
    }
    out
}

struct Replay {
    state: ZchState,
    kb: KbdOut,
    now: u64,
}

impl Replay {
    fn new(cfg: &(Arc<ZchPossibleChords>, ZchConfig)) -> Self {
        let mut state = ZchState::default();
        state.zch_configure(cfg.clone());
        Self {
            state,
            kb: KbdOut::new().unwrap(),
            now: 0,
        }
    }

    fn take_fired(&mut self, after: usize, out: &mut Vec<Fired>) {
        for (keys, chord) in std::mem::take(&mut self.state.zch_activations) {
            out.push(Fired {
                after,
                at: self.now,
                keys,
                output: chord
                    .zch_output
                    .iter()
                    .map(|o| zlog_key(o.osc()))
                    .collect::<Vec<_>>()
                    .join(" "),
            });
        }
    }

    fn tick_to(&mut self, at: u64, after: usize, out: &mut Vec<Fired>) {
        let end = at.min(self.now + FORCED_RESET_MS);
        while self.now < end && !self.state.zch_is_idle() {
            self.state.zch_tick(&mut self.kb, false, false).unwrap();
            self.now += 1;
            self.take_fired(after, out);
        }
        self.now = at;
    }

    fn event(&mut self, i: usize, e: &Event, out: &mut Vec<Fired>) {
        self.tick_to(e.at, i.saturating_sub(1), out);
        if e.is_press {
            self.state.zch_press_key(&mut self.kb, e.osc).unwrap();
        } else {
            self.state.zch_release_key(&mut self.kb, e.osc).unwrap();
        }
        self.take_fired(i, out);
        self.kb.outputs.events.clear();
    }

    /// Continue from where `base` is, as if this replay's idle time had run meanwhile.
    fn resync(&mut self, base: &ZchState) {
        self.state.zchd = base.zchd.clone();
        if self.state.zchd.zchd_enabled_state == ZchEnabledState::WaitEnable {
            let waited =
                base.zch_cfg.zch_cfg_ticks_wait_enable - self.state.zchd.zchd_ticks_until_enabled;
            let left = self
                .state
                .zch_cfg
                .zch_cfg_ticks_wait_enable
                .saturating_sub(waited);
            self.state.zchd.zchd_ticks_until_enabled = left;
            if left == 0 {
                self.state.zchd.zchd_enabled_state = ZchEnabledState::Enabled;
                self.state.zchd.zchd_ticks_until_disable = 0;
            }
        }
    }
}

/// The words a gesture leaves on screen: activations with output that no later one of the
/// same gesture extends or replaces.
fn words(fired: &[Fired]) -> Vec<Fired> {
    fired
        .iter()
        .enumerate()
        .filter(|(i, f)| {
            !f.output.is_empty()
                && !fired[i + 1..].iter().any(|later| {
                    !later.output.is_empty() && f.keys.iter().all(|k| later.keys.contains(k))
                })
        })
        .map(|(_, f)| f.clone())
        .collect()
}

fn same(a: &Fired, b: &Fired) -> bool {
    a.keys == b.keys && a.output == b.output
}

fn zippy_cfg() -> (Arc<ZchPossibleChords>, ZchConfig) {
    let path = std::env::var("ZIPPY_REAL_CFG").expect("set ZIPPY_REAL_CFG to the kanata config");
    let dir = std::path::Path::new(&path).parent().unwrap();
    let files = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "tsv"))
        .map(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            (format!("./{name}"), std::fs::read_to_string(&p).unwrap())
        })
        .collect();
    kanata_parser::cfg::new_from_str(&std::fs::read_to_string(&path).unwrap(), files)
        .expect("valid config")
        .zippy_configs
        .swap_remove(0)
}

fn with_settings(
    cfg: &(Arc<ZchPossibleChords>, ZchConfig),
    min_overlap: Option<u8>,
    idle: u16,
) -> (Arc<ZchPossibleChords>, ZchConfig) {
    let mut cfg = cfg.clone();
    cfg.1.zch_cfg_min_overlap = min_overlap;
    cfg.1.zch_cfg_ticks_wait_enable = idle;
    cfg
}

#[test]
#[ignore = "needs ZIPPY_REPLAY_LOG and ZIPPY_REAL_CFG"]
fn zippy_replay_fidelity() {
    let cfg = zippy_cfg();
    for (n, seg) in load_log().iter().enumerate() {
        for idle in [100, 200] {
            let mut r = Replay::new(&with_settings(&cfg, None, idle));
            let (mut hit, mut recorded, mut extra) = (0, 0, 0);
            let mut states = BTreeMap::<String, usize>::new();
            let mut missed_why = BTreeMap::<String, usize>::new();
            let mut rec = seg.recorded.iter().peekable();
            for g in gestures(seg) {
                let mut fired = vec![];
                let mut diverged_state = false;
                for i in g.clone() {
                    let e = &seg.events[i];
                    r.tick_to(e.at, i.saturating_sub(1), &mut fired);
                    let st = format!("{:?}", r.state.zchd.zchd_enabled_state);
                    if st != e.recorded_state {
                        diverged_state = true;
                    }
                    if e.is_press {
                        *states
                            .entry(if st == e.recorded_state {
                                "same".into()
                            } else {
                                format!("recorded {} replayed {st}", e.recorded_state)
                            })
                            .or_default() += 1;
                    }
                    r.event(i, e, &mut fired);
                }
                let mut want = vec![];
                while rec.peek().is_some_and(|a| a.after < g.end) {
                    want.push(rec.next().unwrap());
                }
                recorded += want.len();
                for w in &want {
                    if let Some(p) = fired.iter().position(|f| same(f, w)) {
                        fired.remove(p);
                        hit += 1;
                    } else {
                        *missed_why
                            .entry(format!(
                                "state diverged {diverged_state}, empty {}, keys {}",
                                w.output.is_empty(),
                                w.keys.len()
                            ))
                            .or_default() += 1;
                    }
                }
                extra += fired.len();
            }
            println!(
                "segment {} idle {idle}: recorded A {recorded}, reproduced {hit} ({:.1} %), extra {extra}; presses {states:?}; missed {missed_why:?}",
                n + 1,
                100.0 * hit as f64 / recorded.max(1) as f64
            );
        }
    }
}

#[derive(Default)]
struct Tally {
    good_kept: usize,
    good_lost: usize,
    corrected_kept: usize,
    corrected_lost: usize,
    new_corrected: usize,
    new_plain: usize,
}

impl std::fmt::Display for Tally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:5} {:4} | {:4} {:4} | {:4} {:4}",
            self.good_kept,
            self.good_lost,
            self.corrected_lost,
            self.corrected_kept,
            self.new_corrected,
            self.new_plain
        )
    }
}

/// Replays the segments recorded with the current timing rules and compares each gesture
/// with the baseline (overlap off, the recorded idle time). After a gesture that produced
/// other words, the variant continues from the baseline's state: the user's later keys are
/// the reaction to the baseline's words.
fn compare(
    seg: &Segment,
    base_cfg: &(Arc<ZchPossibleChords>, ZchConfig),
    cfg: &(Arc<ZchPossibleChords>, ZchConfig),
) -> ([Tally; 3], Vec<u64>) {
    let mut base = Replay::new(base_cfg);
    let mut var = Replay::new(cfg);
    let mut tallies: [Tally; 3] = Default::default();
    let mut delays = vec![];
    let mut diverged = false;
    let mut base_next = vec![];
    let mut var_next = vec![];
    let corrected = |f: &Fired| {
        seg.events[f.after + 1..]
            .iter()
            .filter(|e| e.is_press)
            .take(CORRECTION_PRESSES)
            .any(|e| e.osc == OsCode::KEY_BACKSPACE)
    };
    for g in gestures(seg) {
        let before = g.start.saturating_sub(1);
        base.tick_to(seg.events[g.start].at, before, &mut base_next);
        var.tick_to(seg.events[g.start].at, before, &mut var_next);
        assert!(
            base_next.is_empty() && var_next.is_empty(),
            "no key is held"
        );
        if diverged {
            var.resync(&base.state);
        }
        for i in g {
            base.event(i, &seg.events[i], &mut base_next);
            var.event(i, &seg.events[i], &mut var_next);
        }
        let was = words(&std::mem::take(&mut base_next));
        let mut is = words(&std::mem::take(&mut var_next));
        diverged = was.len() != is.len() || !was.iter().zip(&is).all(|(a, b)| same(a, b));
        for w in &was {
            let t = &mut tallies[w.keys.len().min(3) - 1];
            let kept = is.iter().position(|f| same(f, w)).map(|p| is.remove(p));
            if let Some(k) = &kept
                && w.keys.len() > 1
            {
                delays.push(k.at.saturating_sub(w.at));
            }
            *match (corrected(w), kept.is_some()) {
                (false, true) => &mut t.good_kept,
                (false, false) => &mut t.good_lost,
                (true, true) => &mut t.corrected_kept,
                (true, false) => &mut t.corrected_lost,
            } += 1;
        }
        for n in &is {
            let t = &mut tallies[n.keys.len().min(3) - 1];
            *if corrected(n) {
                &mut t.new_corrected
            } else {
                &mut t.new_plain
            } += 1;
        }
    }
    delays.sort_unstable();
    (tallies, delays)
}

#[test]
#[ignore = "needs ZIPPY_REPLAY_LOG and ZIPPY_REAL_CFG"]
fn zippy_replay_sweep() {
    let cfg = zippy_cfg();
    let log = load_log();
    let seg = log.last().expect("a segment");
    let base = with_settings(&cfg, None, 200);
    println!("                 good         corrected    new");
    println!("  p idle keys  kept lost |  gone kept | corr plain | delay p50 p95");
    for p in [
        None,
        Some(30),
        Some(40),
        Some(50),
        Some(55),
        Some(60),
        Some(65),
        Some(70),
    ] {
        for idle in [200, 125, 100, 50, 0] {
            let (tallies, delays) = compare(seg, &base, &with_settings(&cfg, p, idle));
            let pct = |q: usize| delays[delays.len() * q / 100];
            for (n, t) in tallies.iter().enumerate() {
                let p = p.map_or("off".into(), |p| p.to_string());
                let keys = ["1 ", "2 ", "3+"][n];
                println!("{p:>3} {idle:4} {keys}   {t} | {} {}", pct(50), pct(95));
            }
        }
    }
}
