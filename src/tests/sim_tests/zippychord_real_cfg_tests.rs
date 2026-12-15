//! Typing vs. chording on the user's REAL config (`ZIPPY_REAL_CFG` = path to the
//! `.kbd`; every `*.tsv` beside it is provided as `./<name>`).
//!
//! An executable specification for zippychord's typing/chording separation:
//! - `zippy_real_cfg_typing_is_literal_spec`: typing-shaped input (words, rollover of
//!   at most two keys) yields exactly the typed text, i.e. no chord fires. Intentionally
//!   RED without `chord-min-overlap`: idle re-enable and the chord deadline cannot tell a
//!   rolled pair after a pause from a chord. The option removes most failures, but a
//!   generated roll can overlap as long as a chord does.
//! - `zippy_real_cfg_typing_is_literal_now`: the same, minus the typing streams in which
//!   the current rules allow a chord (`rolls_into_chord_after_idle`,
//!   `may_complete_prefix_followup`), for any `chord-min-overlap`.
//! - `zippy_real_cfg_overlap_edge`: the same presses are typing when released just before
//!   `chord-min-overlap` is reached, and the chord just after it or while still held.
//! - `zippy_real_cfg_chording_expands`: chord-shaped input (all keys held at once,
//!   any press order, small spread) yields each chord's output plus the smart space,
//!   also when a followup completes a chord (incl. an empty-output prefix chord).
//!
//! The observable is the net output key stream, compared against the keys the
//! layer emits for each typed letter, so the OS layout (y/z swap) does not matter.
//! Both are `#[ignore]`d because they need the external config.

use super::kanata_proptest::{
    CHORD_GAP_MS, CHORD_HOLD_MS, CHORD_SPREAD_MS, Cap, ChordGesture, FOLLOWUP_GAP_MS,
    GESTURE_IDLE_MS, InvCtx, Timeline, arb_chord_gesture, arb_key_timing, capset, chord_timeline,
    net_keys, overlap_ms, run_invariants, timeline_to_sim, typing_timeline, typing_times,
};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use rustc_hash::FxHashMap;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

const TYPING_LAYER: &str = "level1";
const EXTRA_WORDS: &[&str] = &[
    "the",
    "and",
    "resources",
    "you",
    "of",
    "to",
    "in",
    "is",
    "that",
    "with",
    "for",
    "our",
];

/// Minimal failures found by the generators, replayed before the random cases.
/// `(sim event stream, expected text)`. They run with the `defzippy` timers they were
/// recorded under (`RECORDED_TIMERS`), the random cases with the live config's.
const RECORDED_TIMERS: &[(&str, u32)] = &[
    ("on-first-press-chord-deadline", 50),
    ("followup-chord-deadline", 300),
    ("idle-reactivate-time", 100),
];
const TYPING_SPEC_EXAMPLES: &[(&str, &str)] = &[
    // `le` rolled 49 ms apart, 100 ms after the previous release: allowed by today's rules
    (
        "t:500 d:r t:50 u:r t:30 d:h t:50 u:h t:100 d:i t:49 d:f t:1 u:i t:49 u:f t:30 d:␣ t:50 u:␣ t:500",
        "able ",
    ),
    RESOURCES,
];
const TYPING_NOW_EXAMPLES: &[(&str, &str)] = &[
    RESOURCES,
    // after the prefix chord `a` (of `a vi`), `ct` rolled 49 ms apart is typing, not "can't"
    (
        "t:500 d:r t:84 u:r t:1 d:a t:49 d:s t:1 u:a t:49 u:s t:30 d:␣ t:50 u:␣ t:500",
        "act ",
    ),
    // `cn` -> "can " leaves its followups pending; the prefix chord `o` 100 ms later gets
    // its own chord deadline, so `u` 80 ms after `o` is typing
    (
        "t:500 d:a d:j t:50 u:a u:j t:100 d:g t:80 d:e t:30 u:g u:e t:500",
        "can ou",
    ),
];
/// Hardware log of "resources" up to `u`; the rest is typed without rollover.
const RESOURCES: (&str, &str) = (
    "t:500 d:k t:113 u:k t:14 d:f t:92 u:f t:44 d:l t:119 d:g t:8 u:l t:65 d:e t:63 u:g \
     t:27 u:e t:55 d:k t:80 u:k t:80 d:a t:80 u:a t:80 d:f t:80 u:f t:80 d:l t:80 u:l \
     t:80 d:␣ t:80 u:␣ t:500",
    "resources ",
);
const CHORDING_EXAMPLES: &[(&str, &str)] = &[
    // `b` of `abt` -> "about " still held, then `o`: a held key of a finished word cannot
    // start the prefix chord `bo`, so `o` is typing
    (
        "t:500 d:r d:h d:s t:30 u:r u:s t:10 d:g t:30 u:h u:g t:500",
        "about o",
    ),
    // prefix chord `o`, then prefix chord `bo` while `o` is held, then followup `th`: the
    // followup must erase only the two echoed keys, not the space before them
    (
        "t:500 d:␣ d:r t:50 u:␣ u:r t:400 d:g d:h t:50 u:h u:g d:s d:u t:50 u:s u:u t:500",
        "a both ",
    ),
    // a lone tap of the prefix root `o` (or `a`), then its followup window ends: the tap is
    // final text, and a chord starting with that key is a fresh chord
    (
        "t:500 d:g t:60 u:g t:1000 d:g t:10 d:e t:40 u:g u:e t:500",
        "oyou ",
    ),
    (
        "t:500 d:r t:60 u:r t:1000 d:g t:10 d:e t:40 u:g u:e t:500",
        "ayou ",
    ),
    (
        "t:500 d:g t:60 u:g t:400 d:d t:1 d:j t:30 u:d u:j t:500",
        "oin ",
    ),
    // `o` of followup `in fo` is also the prefix chord `o` of `o auth`
    (
        "t:500 d:d d:j t:50 u:d u:j d:g d:y t:50 u:y u:g t:500",
        "info ",
    ),
];

/// Slack for the sim's 1 ms ticks around the configured timer boundaries.
const TIMER_MARGIN_MS: u32 = 2;

struct Chord {
    /// Input chars, incl. a leading ' '.
    keys: Vec<char>,
    output: String,
    followups: Vec<(Vec<char>, String)>,
}

struct Typing {
    text: String,
    times: Vec<(u32, u32)>,
    sim: String,
}

/// The same presses released just before and just after the overlap is reached, and not
/// released at all.
#[derive(Debug)]
struct OverlapEdge {
    percent: u8,
    taphold_space: bool,
    released_before: Option<String>,
    released_after: String,
    /// Absent if it would hold the tap-hold space past its timeout.
    still_held: Option<String>,
    typed: String,
    expanded: String,
}

struct RealCfg {
    cfg: String,
    files: FxHashMap<String, String>,
    /// Typed char -> physical (defsrc) key name fed to the sim.
    phys: BTreeMap<char, String>,
    /// Typed char -> output key name the layer emits for it.
    out: BTreeMap<char, String>,
    words: Vec<String>,
    /// Every root chord the generators use, with the followups they use.
    chords: Vec<Chord>,
    chord_deadline: u32,
    followup_deadline: u32,
    idle_reactivate: u32,
}

fn real_cfg() -> &'static RealCfg {
    static CFG: OnceLock<RealCfg> = OnceLock::new();
    CFG.get_or_init(load_real_cfg)
}

fn load_real_cfg() -> RealCfg {
    let path = std::env::var("ZIPPY_REAL_CFG").expect(
        "set ZIPPY_REAL_CFG to the path of the real kanata config (e.g. kanata-config/bone_mac.kbd)",
    );
    let cfg = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    let dir = Path::new(&path).parent().unwrap();
    let mut files = FxHashMap::default();
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().is_some_and(|e| e == "tsv") {
            let name = p.file_name().unwrap().to_string_lossy();
            files.insert(format!("./{name}"), std::fs::read_to_string(&p).unwrap());
        }
    }
    let phys = typing_keys(&cfg);
    let out = emitted_keys(&cfg, &files, &phys);
    let tsv = files
        .get("./chords.tsv")
        .expect("chords.tsv next to the config");
    let entries: Vec<(&str, &str)> = tsv
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with("//"))
        .map(|l| l.split_once('\t').expect("chord line has a tab"))
        .collect();

    let is_word = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_ascii_lowercase());
    let mut words: Vec<String> = entries
        .iter()
        .flat_map(|(_, o)| o.split(' '))
        .chain(EXTRA_WORDS.iter().copied())
        .filter(|w| is_word(w))
        .map(str::to_string)
        .collect();
    words.sort();
    words.dedup();

    // Roots and their direct followups with typable keys and letter/space output:
    // anything else needs modelling the oracle does not do.
    let typable = |keys: &str| {
        let keys = keys.strip_prefix(' ').unwrap_or(keys);
        let mut seen = keys.chars().collect::<Vec<_>>();
        seen.sort_unstable();
        seen.dedup();
        is_word(keys) && seen.len() == keys.len()
    };
    let letters = |o: &str| o.chars().all(|c| c.is_ascii_alphabetic() || c == ' ');
    // A followup line also defines its root; without a line of its own (`opt ns` has one in
    // `top`) that root is a prefix chord with empty output.
    let key_set = |keys: &str| keys.chars().collect::<BTreeSet<_>>();
    let mut roots: Vec<(&str, &str)> = entries
        .iter()
        .map(|(i, _)| {
            let lead = usize::from(i.starts_with(' '));
            let end = i[lead..].find(' ').map_or(i.len(), |e| e + lead);
            &i[..end]
        })
        .map(|r| {
            (
                r,
                entries
                    .iter()
                    .find(|(i, _)| !i.trim_start().contains(' ') && key_set(i) == key_set(r))
                    .map_or("", |(_, o)| *o),
            )
        })
        .collect();
    roots.sort_unstable();
    roots.dedup();
    let chords = roots
        .into_iter()
        .filter(|(i, o)| typable(i) && letters(o))
        .map(|(i, o)| Chord {
            keys: i.chars().collect(),
            output: o.to_string(),
            followups: entries
                .iter()
                .filter_map(|(j, fo)| {
                    let f = j.strip_prefix(&format!("{i} "))?;
                    (is_word(f) && typable(f) && !fo.is_empty() && letters(fo))
                        .then(|| (f.chars().collect(), fo.to_string()))
                })
                .collect(),
        })
        .collect();
    RealCfg {
        chord_deadline: zippy_setting(&cfg, "on-first-press-chord-deadline"),
        followup_deadline: zippy_setting(&cfg, "followup-chord-deadline"),
        idle_reactivate: zippy_setting(&cfg, "idle-reactivate-time"),
        cfg,
        files,
        phys,
        out,
        words,
        chords,
    }
}

/// Byte range of the value of `defzippy` setting `name`.
fn zippy_setting_span(cfg: &str, name: &str) -> std::ops::Range<usize> {
    let zippy = cfg.find("(defzippy").expect("config has defzippy");
    let at = zippy
        + cfg[zippy..]
            .find(name)
            .unwrap_or_else(|| panic!("defzippy sets no {name}"))
        + name.len();
    let start = at + cfg[at..].find(|c: char| !c.is_whitespace()).unwrap();
    start..start + cfg[start..].find(char::is_whitespace).unwrap()
}

fn zippy_setting(cfg: &str, name: &str) -> u32 {
    cfg[zippy_setting_span(cfg, name)].parse().unwrap()
}

fn with_recorded_timers(cfg: &str) -> String {
    let mut cfg = cfg.to_string();
    for (name, value) in RECORDED_TIMERS {
        let span = zippy_setting_span(&cfg, name);
        cfg.replace_range(span, &value.to_string());
    }
    cfg
}

const MIN_OVERLAP: &str = "chord-min-overlap";

/// `cfg` with `chord-min-overlap` set to `percent`, or absent.
fn with_min_overlap(cfg: &str, percent: Option<u8>) -> String {
    let mut cfg = cfg.to_string();
    if cfg[cfg.find("(defzippy").unwrap()..].contains(MIN_OVERLAP) {
        let value = zippy_setting_span(&cfg, MIN_OVERLAP);
        let name = cfg[..value.start].rfind(MIN_OVERLAP).unwrap();
        cfg.replace_range(name..value.end, "");
    }
    if let Some(p) = percent {
        let end = zippy_setting_span(&cfg, "on-first-press-chord-deadline").end;
        cfg.insert_str(end, &format!(" {MIN_OVERLAP} {p}"));
    }
    cfg
}

/// `cfg` with the typing layer's space on the config's tap-hold for it, so that the layout
/// holds back the keys of leading-space chords.
fn with_taphold_space(cfg: &str, taphold: bool) -> String {
    let mut cfg = cfg.to_string();
    if taphold {
        let layer = cfg.find(&format!("(deflayer {TYPING_LAYER}")).unwrap();
        let space = layer + cfg[layer..].find(" spc ").unwrap() + 1;
        cfg.replace_range(space..space + 3, "@spm");
    }
    cfg
}

/// Absent, or a value that every generated chord gesture reaches.
fn arb_reached_overlap() -> impl Strategy<Value = Option<u8>> {
    let max = (1..=99)
        .rev()
        .find(|&p| {
            overlap_ms(u32::from(*CHORD_SPREAD_MS.end()), p) + TIMER_MARGIN_MS
                <= u32::from(*CHORD_HOLD_MS.start())
        })
        .unwrap();
    prop::option::of(1..=max)
}

fn arb_any_overlap() -> impl Strategy<Value = Option<u8>> {
    prop::option::weighted(0.75, 1u8..=99)
}

fn layer_tokens<'a>(cfg: &'a str, head: &str) -> Vec<&'a str> {
    let start = cfg
        .find(head)
        .unwrap_or_else(|| panic!("config has no `{head}`"))
        + head.len();
    let body = &cfg[start..start + cfg[start..].find(')').unwrap()];
    body.lines()
        .flat_map(|l| l.split(";;").next().unwrap().split_whitespace())
        .collect()
}

/// Lowercase letters and space of the typing layer -> their defsrc key.
fn typing_keys(cfg: &str) -> BTreeMap<char, String> {
    let src = layer_tokens(cfg, "(defsrc");
    let layer = layer_tokens(cfg, &format!("(deflayer {TYPING_LAYER}"));
    assert_eq!(
        src.len(),
        layer.len(),
        "defsrc and {TYPING_LAYER} differ in length"
    );
    let mut phys = BTreeMap::new();
    for (s, l) in src.iter().zip(&layer) {
        let c = match *l {
            "spc" => ' ',
            l if l.len() == 1 && l.as_bytes()[0].is_ascii_lowercase() => l.as_bytes()[0] as char,
            _ => continue,
        };
        assert!(
            phys.insert(c, s.to_string()).is_none(),
            "{c:?} twice in {TYPING_LAYER}"
        );
    }
    assert_eq!(
        phys.len(),
        27,
        "{TYPING_LAYER} must hold a-z and space: {phys:?}"
    );
    phys
}

/// Taps every typing key alone (zippy cannot chord a lone key) and records what it emits.
fn emitted_keys(
    cfg: &str,
    files: &FxHashMap<String, String>,
    phys: &BTreeMap<char, String>,
) -> BTreeMap<char, String> {
    let sim: Vec<String> = phys
        .values()
        .map(|k| format!("t:300 d:{k} t:30 u:{k}"))
        .collect();
    let raw = super::simulate_with_file_content(cfg, &sim.join(" "), files.clone());
    let emitted = net_keys(&raw);
    assert_eq!(emitted.len(), phys.len(), "one key per tap expected: {raw}");
    phys.keys().copied().zip(emitted).collect()
}

impl RealCfg {
    fn expected_keys(&self, text: &str) -> Vec<String> {
        text.chars()
            .map(|c| {
                let name = &self.out[&c.to_ascii_lowercase()];
                if c.is_ascii_uppercase() {
                    format!("S-{name}")
                } else {
                    name.clone()
                }
            })
            .collect()
    }

    /// Best-effort text rendering of output keys, for failure messages.
    fn render(&self, keys: &[String]) -> String {
        keys.iter()
            .map(|k| {
                let (shift, name) = k
                    .strip_prefix("S-")
                    .map_or((false, k.as_str()), |n| (true, n));
                match self.out.iter().find(|(_, n)| *n == name) {
                    Some((&c, _)) if shift => c.to_ascii_uppercase().to_string(),
                    Some((&c, _)) => c.to_string(),
                    None => format!("<{k}>"),
                }
            })
            .collect()
    }

    fn check_produces(
        &self,
        cfg: &str,
        sim: &str,
        expected_text: &str,
    ) -> Result<(), TestCaseError> {
        let raw = self.check_well_formed(cfg, sim)?;
        let got = net_keys(&raw);
        let want = self.expected_keys(expected_text);
        prop_assert!(
            got == want,
            "\n  expected text: {:?}\n  produced text: {:?}\n  sim: {}\n  expected keys: {:?}\n  produced keys: {:?}",
            expected_text,
            self.render(&got),
            sim,
            want,
            got
        );
        Ok(())
    }

    fn arb_typing(&'static self) -> impl Strategy<Value = Typing> {
        prop::collection::vec(prop::sample::select(self.words.clone()), 1..=6)
            .prop_flat_map(move |words| {
                let text: String = words.iter().map(|w| format!("{w} ")).collect();
                let n = text.chars().count();
                (Just(text), prop::collection::vec(arb_key_timing(), n))
            })
            .prop_map(move |(text, timings)| {
                let keys: Vec<_> = text
                    .chars()
                    .map(|c| self.phys[&c].clone())
                    .zip(timings)
                    .collect();
                let times = typing_times(&keys, GESTURE_IDLE_MS);
                let sim = timeline_to_sim(typing_timeline(&keys, &times), GESTURE_IDLE_MS);
                Typing { text, times, sim }
            })
    }

    /// Whether the key at `i` is pressed after `idle-reactivate-time` without any key
    /// press or release, i.e. with zippy enabled.
    fn idle_before(&self, t: &Typing, i: usize) -> bool {
        let press = t.times[i].0;
        let last_activity = t.times[..i]
            .iter()
            .flat_map(|&(p, r)| [p, r])
            .filter(|&at| at < press)
            .max()
            .unwrap_or(0);
        press - last_activity + TIMER_MARGIN_MS >= self.idle_reactivate
    }

    /// Narrowing: a key typed after idle and the next key pressed within the chord
    /// deadline may form a main chord, if the two keys overlap by `min_overlap`.
    fn rolls_into_chord_after_idle(&self, t: &Typing, min_overlap: Option<u8>) -> bool {
        (0..t.times.len() - 1).any(|i| {
            let ((press, release), (next_press, next_release)) = (t.times[i], t.times[i + 1]);
            let spread = next_press - press;
            let reaches_overlap = min_overlap.is_none_or(|p| {
                release.min(next_release) + TIMER_MARGIN_MS
                    >= next_press + overlap_ms(spread.saturating_sub(TIMER_MARGIN_MS), p)
            });
            self.idle_before(t, i)
                && spread <= self.chord_deadline + TIMER_MARGIN_MS
                && reaches_overlap
        })
    }

    /// Whether some root chord of the file needs more keys on top of `keys`.
    fn is_extendable(&self, keys: &[char]) -> bool {
        self.files["./chords.tsv"].lines().any(|l| {
            let lead = usize::from(l.starts_with(' '));
            let end = l[lead..].find([' ', '\t']).map_or(l.len(), |e| e + lead);
            let root: BTreeSet<char> = l[..end].chars().collect();
            root.len() > keys.len() && keys.iter().all(|k| root.contains(k))
        })
    }

    /// A multi-key chord, or a multi-key followup after its root, around the moment it
    /// reaches a random `chord-min-overlap`.
    fn arb_overlap_edge(&'static self) -> impl Strategy<Value = OverlapEdge> {
        let targets: Vec<(usize, Option<usize>)> = (0..self.chords.len())
            .flat_map(|i| {
                let c = &self.chords[i];
                (c.keys.len() > 1 && !c.output.is_empty())
                    .then_some((i, None))
                    .into_iter()
                    .chain(
                        (0..c.followups.len())
                            .filter(|&j| c.followups[j].0.len() > 1)
                            .map(move |j| (i, Some(j))),
                    )
            })
            .collect();
        prop::sample::select(targets)
            .prop_flat_map(move |(i, j)| {
                let c = &self.chords[i];
                let n = j.map_or(c.keys.len(), |j| c.followups[j].0.len());
                (
                    Just((i, j)),
                    arb_chord_gesture(c.keys.len()),
                    FOLLOWUP_GAP_MS,
                    arb_chord_gesture(n),
                    1u8..=90,
                    any::<bool>(),
                )
            })
            .prop_map(
                move |((i, j), mut root, gap, mut last, percent, taphold_space)| {
                    let widest = u32::from(*CHORD_SPREAD_MS.end());
                    root.hold = root
                        .hold
                        .max((overlap_ms(widest, percent) + TIMER_MARGIN_MS) as u16);
                    let c = &self.chords[i];
                    let typed = |keys: &[char], g: &ChordGesture| -> String {
                        g.press_order.iter().map(|&k| keys[k]).collect()
                    };
                    let spaced = |o: &str| {
                        if o.is_empty() || o.ends_with(' ') {
                            o.to_string()
                        } else {
                            format!("{o} ")
                        }
                    };
                    let (keys, output) = j.map_or((&c.keys, &c.output), |j| {
                        (&c.followups[j].0, &c.followups[j].1)
                    });
                    let (mut tl, mut start, mut before) =
                        (Timeline::new(), GESTURE_IDLE_MS, String::new());
                    if j.is_some() {
                        let root_end;
                        (tl, root_end) = chord_timeline(&self.phys_keys(&c.keys), &root, start);
                        start = root_end + u32::from(gap) + c.keys.len() as u32;
                        before = if c.output.is_empty() {
                            typed(&c.keys, &root)
                        } else {
                            spaced(&c.output)
                        };
                    }
                    last = last.with_distinct_times();
                    let offsets = &last.press_offsets;
                    let spread =
                        u32::from(offsets.iter().max().unwrap() - offsets.iter().min().unwrap());
                    let threshold = overlap_ms(spread, percent);
                    let mut sim_held = |hold: u32| {
                        last.hold = hold as u16;
                        let (part, _) = chord_timeline(&self.phys_keys(keys), &last, start);
                        tl.iter().cloned().chain(part).collect::<Timeline>()
                    };
                    let press_only = |tl: Timeline| -> Timeline {
                        let last_press = tl.iter().filter(|e| e.1).map(|e| e.0).max().unwrap();
                        tl.into_iter().filter(|e| e.0 <= last_press).collect()
                    };
                    let waits_for_longer = j.is_some() || self.is_extendable(keys);
                    let deadline = if waits_for_longer {
                        self.chord_deadline.max(self.followup_deadline)
                    } else {
                        0
                    };
                    // Up to here the longest gesture releases space before its 200 ms timeout.
                    let taphold_space = taphold_space && percent <= 70;
                    OverlapEdge {
                        percent,
                        taphold_space,
                        released_before: (threshold > TIMER_MARGIN_MS).then(|| {
                            timeline_to_sim(sim_held(threshold - TIMER_MARGIN_MS), GESTURE_IDLE_MS)
                        }),
                        released_after: timeline_to_sim(
                            sim_held(threshold + TIMER_MARGIN_MS),
                            GESTURE_IDLE_MS,
                        ),
                        still_held: (!taphold_space).then(|| {
                            timeline_to_sim(
                                press_only(sim_held(1)),
                                threshold.max(deadline) + TIMER_MARGIN_MS,
                            )
                        }),
                        typed: format!("{before}{}", typed(keys, &last)),
                        expanded: spaced(output),
                    }
                },
            )
    }

    /// Narrowing: after a single-key prefix chord (empty output, with followups) typed
    /// after idle, its followups may fire when the next key is pressed after its release,
    /// within the followup deadline, and belongs to one of them.
    fn may_complete_prefix_followup(&self, t: &Typing) -> bool {
        let chars: Vec<char> = t.text.chars().collect();
        (0..chars.len() - 1).any(|i| {
            let (next_press, release) = (t.times[i + 1].0, t.times[i].1);
            self.idle_before(t, i)
                && next_press + TIMER_MARGIN_MS >= release
                && next_press <= release + self.followup_deadline + TIMER_MARGIN_MS
                && self.chords.iter().any(|c| {
                    c.keys == [chars[i]]
                        && c.output.is_empty()
                        && c.followups.iter().any(|(f, _)| f.contains(&chars[i + 1]))
                })
        })
    }

    /// Runs `sim` and checks the output-key invariants; returns the raw output events.
    fn check_well_formed(&self, cfg: &str, sim: &str) -> Result<String, TestCaseError> {
        let raw = super::simulate_with_file_content(cfg, sim, self.files.clone());
        let count = |kind| sim.split(' ').filter(|e| e.starts_with(kind)).count();
        let ctx = InvCtx {
            events: &raw,
            quiescent: count("d:") == count("u:"),
            step_events: "",
            prev_text: "",
            corrective: false,
        };
        if let Err((id, e)) = run_invariants(&capset(&[Cap::OutputKeyState]), &ctx) {
            return Err(TestCaseError::fail(format!(
                "invariant `{id}` violated: {e}\n  sim: {sim}"
            )));
        }
        Ok(raw)
    }

    fn phys_keys<'a>(&'a self, keys: impl IntoIterator<Item = &'a char>) -> Vec<String> {
        keys.into_iter().map(|c| self.phys[c].clone()).collect()
    }

    /// Indices of the prefix chords (empty output) that contain `key`.
    fn prefixes_with(&self, key: char) -> Vec<usize> {
        (0..self.chords.len())
            .filter(|&p| self.chords[p].output.is_empty() && self.chords[p].keys.contains(&key))
            .collect()
    }

    /// Every gesture that keeps one key of a finished chord or followup held while the
    /// rest of a prefix chord containing that key is pressed. `(description, sim)`.
    fn held_over_shapes(&self) -> Vec<(String, String)> {
        // The verifier's repro timings: the held-over press lands inside the chord deadline.
        let sim = |events: &[(&str, &[String], u32)]| {
            let mut out = vec!["t:500".to_string()];
            for (verb, keys, gap) in events {
                out.extend(keys.iter().map(|k| match *verb {
                    "d" | "u" => format!("{verb}:{k}"),
                    _ => unreachable!(),
                }));
                out.push(format!("t:{gap}"));
            }
            out.push("t:500".into());
            out.join(" ")
        };
        let mut shapes = Vec::new();
        for (i, c) in self.chords.iter().enumerate() {
            let rest_of = |p: usize, held: &[char]| -> Option<Vec<char>> {
                let rest: Vec<char> = self.chords[p]
                    .keys
                    .iter()
                    .copied()
                    .filter(|k| !held.contains(k))
                    .collect();
                (p != i && !rest.is_empty()).then_some(rest)
            };
            if !c.output.is_empty() {
                for &k in &c.keys {
                    for p in self.prefixes_with(k) {
                        let Some(rest) = rest_of(p, &[k]) else {
                            continue;
                        };
                        let others: Vec<char> =
                            c.keys.iter().copied().filter(|&o| o != k).collect();
                        shapes.push((
                            format!("chord {:?} keep {k:?} press {rest:?}", c.output),
                            sim(&[
                                ("d", &self.phys_keys(&c.keys), 30),
                                ("u", &self.phys_keys(&others), 10),
                                ("d", &self.phys_keys(&rest), 30),
                                ("u", &self.phys_keys([&k].into_iter().chain(&rest)), 0),
                            ]),
                        ));
                    }
                }
            }
            for (f, fo) in &c.followups {
                for &k in f {
                    for p in self.prefixes_with(k) {
                        let Some(rest) = rest_of(p, f) else { continue };
                        shapes.push((
                            format!("chord {:?} followup {fo:?} held, press {rest:?}", c.keys),
                            sim(&[
                                ("d", &self.phys_keys(&c.keys), 30),
                                ("u", &self.phys_keys(&c.keys), 60),
                                ("d", &self.phys_keys(f), 30),
                                ("d", &self.phys_keys(&rest), 30),
                                ("u", &self.phys_keys(f.iter().chain(&rest)), 0),
                            ]),
                        ));
                    }
                }
            }
        }
        shapes
    }

    /// `(index into the last gesture's keys to keep held, rest of a prefix chord with it)`.
    fn held_over_candidates(&self, i: usize, j: Option<usize>) -> Vec<(usize, Vec<char>)> {
        let c = &self.chords[i];
        let last: &[char] = j.map_or(&c.keys, |j| &c.followups[j].0);
        last.iter()
            .enumerate()
            .flat_map(|(held, &k)| self.prefixes_with(k).into_iter().map(move |p| (held, p)))
            .filter_map(|(held, p)| {
                let rest: Vec<char> = self.chords[p]
                    .keys
                    .iter()
                    .copied()
                    .filter(|x| !last.contains(x))
                    .collect();
                (!rest.is_empty()).then_some((held, rest))
            })
            .collect()
    }

    /// A chord (or chord and followup) whose last gesture keeps one key held while the
    /// rest of a prefix chord containing it is pressed.
    fn arb_held_over(&'static self) -> impl Strategy<Value = String> {
        let pairs: Vec<(usize, Option<usize>)> = (0..self.chords.len())
            .flat_map(|i| {
                let c = &self.chords[i];
                (!c.output.is_empty())
                    .then_some((i, None))
                    .into_iter()
                    .chain((0..c.followups.len()).map(move |j| (i, Some(j))))
            })
            .filter(|&(i, j)| !self.held_over_candidates(i, j).is_empty())
            .collect();
        prop::sample::select(pairs)
            .prop_flat_map(move |(i, j)| {
                let c = &self.chords[i];
                let candidates = self.held_over_candidates(i, j);
                (
                    Just((i, j)),
                    arb_chord_gesture(c.keys.len()),
                    j.map_or(Just(None).boxed(), |j| {
                        (arb_chord_gesture(c.followups[j].0.len()), FOLLOWUP_GAP_MS)
                            .prop_map(Some)
                            .boxed()
                    }),
                    prop::sample::select(candidates),
                    0u16..=40,
                )
            })
            .prop_map(
                move |((i, j), root_gesture, followup, (held, rest), lead)| {
                    let c = &self.chords[i];
                    let (mut tl, mut end) =
                        chord_timeline(&self.phys_keys(&c.keys), &root_gesture, GESTURE_IDLE_MS);
                    let (last_keys, mut last_tl) = match (j, followup) {
                        (None, None) => (c.keys.clone(), std::mem::take(&mut tl)),
                        (Some(j), Some((g, gap))) => {
                            let keys = c.followups[j].0.clone();
                            let (part, e) =
                                chord_timeline(&self.phys_keys(&keys), &g, end + u32::from(gap));
                            end = e;
                            (keys, part)
                        }
                        _ => unreachable!("a followup gesture comes with a followup"),
                    };
                    // Keep `held` down past the others' release, then press the rest of the
                    // prefix chord `lead` ms later.
                    let held_key = self.phys[&last_keys[held]].clone();
                    last_tl.retain(|(_, is_press, k)| *is_press || *k != held_key);
                    let press_at = end + u32::from(lead);
                    for (n, k) in self.phys_keys(&rest).into_iter().enumerate() {
                        last_tl.push((press_at + n as u32, true, k));
                    }
                    let release_at = press_at + 60;
                    last_tl.push((release_at, false, held_key));
                    for (n, k) in self.phys_keys(&rest).into_iter().enumerate() {
                        last_tl.push((release_at + 1 + n as u32, false, k));
                    }
                    tl.extend(last_tl);
                    timeline_to_sim(tl, GESTURE_IDLE_MS)
                },
            )
    }

    /// Random overlapping rolls over the chord keys: at most 4 held, 0-250 ms apart.
    fn arb_roll(&'static self) -> impl Strategy<Value = String> {
        let mut keys: Vec<char> = self.chords.iter().flat_map(|c| c.keys.clone()).collect();
        keys.sort_unstable();
        keys.dedup();
        let step = (any::<bool>(), 0..keys.len(), 0usize..4, 0u32..=250);
        prop::collection::vec(step, 6..20).prop_map(move |steps| {
            let mut held: Vec<char> = Vec::new();
            let mut sim = vec![format!("t:{GESTURE_IDLE_MS}")];
            for (press, k, pick, gap) in steps {
                if held.is_empty() || (press && held.len() < 4 && !held.contains(&keys[k])) {
                    held.push(keys[k]);
                    sim.push(format!("d:{}", self.phys[&keys[k]]));
                } else {
                    let c = held.remove(pick % held.len());
                    sim.push(format!("u:{}", self.phys[&c]));
                }
                sim.push(format!("t:{gap}"));
            }
            for c in held {
                sim.push(format!("u:{} t:5", self.phys[&c]));
            }
            sim.push(format!("t:{GESTURE_IDLE_MS}"));
            sim.join(" ")
        })
    }

    fn arb_chording(&'static self) -> impl Strategy<Value = (String, String)> {
        let with_output: Vec<usize> = (0..self.chords.len())
            .filter(|&i| !self.chords[i].output.is_empty())
            .collect();
        let with_followup: Vec<(usize, usize)> = (0..self.chords.len())
            .flat_map(|i| (0..self.chords[i].followups.len()).map(move |j| (i, j)))
            .collect();
        let gesture = move |keys: &[char]| arb_chord_gesture(keys.len());
        let plain = prop::sample::select(with_output.clone()).prop_flat_map(move |i| {
            (
                Just((i, None)),
                gesture(&self.chords[i].keys),
                Just(None),
                Just(None),
            )
        });
        // A lone tap of a one-key prefix root, its followup window left to expire, then a
        // chord pressed root key first.
        let tapped: Vec<(char, usize)> = (0..self.chords.len())
            .filter(|&r| self.chords[r].output.is_empty() && self.chords[r].keys.len() == 1)
            .flat_map(|r| {
                let root = self.chords[r].keys[0];
                with_output
                    .iter()
                    .copied()
                    .filter(move |&i| {
                        self.chords[i].keys.len() > 1 && self.chords[i].keys.contains(&root)
                    })
                    .map(move |i| (root, i))
            })
            .collect();
        let pause = self.followup_deadline + TIMER_MARGIN_MS..=self.followup_deadline + 700;
        let prefix_tap = prop::sample::select(tapped).prop_flat_map(move |(root, i)| {
            let keys = &self.chords[i].keys;
            let at = keys.iter().position(|&k| k == root).unwrap();
            (
                Just((i, None)),
                gesture(keys).prop_map(move |mut g| {
                    g.press_order.retain(|&k| k != at);
                    g.press_order.insert(0, at);
                    g
                }),
                Just(None),
                (Just(root), pause.clone()).prop_map(Some),
            )
        });
        let prefixed: Vec<(usize, usize)> = with_followup
            .iter()
            .copied()
            .filter(|&(i, _)| self.chords[i].output.is_empty())
            .collect();
        let followed = move |pairs: Vec<(usize, usize)>| {
            prop::sample::select(pairs).prop_flat_map(move |(i, j)| {
                (
                    Just((i, Some(j))),
                    gesture(&self.chords[i].keys),
                    (gesture(&self.chords[i].followups[j].0), FOLLOWUP_GAP_MS).prop_map(Some),
                    Just(None),
                )
            })
        };
        // Prefix chords are a few percent of the followup pairs, so they get their own arm.
        let one = (
            prop_oneof![
                plain,
                followed(with_followup),
                followed(prefixed),
                prefix_tap
            ],
            CHORD_GAP_MS,
        );
        prop::collection::vec(one, 1..=4).prop_map(move |seq| {
            let mut tl = Timeline::new();
            let mut text = String::new();
            let mut at = GESTURE_IDLE_MS;
            for (((i, j), root_gesture, followup, tap), gap) in seq {
                if let Some((root, pause)) = tap {
                    let key = self.phys[&root].clone();
                    tl.push((at, true, key.clone()));
                    tl.push((at + 60, false, key));
                    at += 60 + pause;
                    text.push(root);
                }
                let chord = &self.chords[i];
                let phys = |keys: &[char]| -> Vec<String> {
                    keys.iter().map(|c| self.phys[c].clone()).collect()
                };
                let (part, mut end) = chord_timeline(&phys(&chord.keys), &root_gesture, at);
                tl.extend(part);
                let output = match (j, followup) {
                    (None, None) => &chord.output,
                    (Some(j), Some((followup_gesture, followup_gap))) => {
                        let (keys, output) = &chord.followups[j];
                        let start = end + u32::from(followup_gap);
                        let (part, followup_end) =
                            chord_timeline(&phys(keys), &followup_gesture, start);
                        tl.extend(part);
                        end = followup_end;
                        output
                    }
                    _ => unreachable!("a followup gesture comes with a followup"),
                };
                at = end + u32::from(gap);
                text.push_str(output);
                // smart-space full
                if !output.ends_with(' ') {
                    text.push(' ');
                }
            }
            (timeline_to_sim(tl, GESTURE_IDLE_MS), text)
        })
    }
}

fn run<T: std::fmt::Debug>(
    examples: &[(&str, &str)],
    strategy: impl Strategy<Value = T>,
    cases: u32,
    case: impl Fn(&T) -> (String, &str, &str),
) {
    let cfg = real_cfg();
    let failed: Vec<String> = examples
        .iter()
        .filter_map(|(sim, text)| {
            let recorded = with_min_overlap(&with_recorded_timers(&cfg.cfg), None);
            cfg.check_produces(&recorded, sim, text).err()
        })
        .map(|e| e.to_string())
        .collect();
    assert!(
        failed.is_empty(),
        "static examples failed:\n{}",
        failed.join("\n")
    );
    let mut runner = TestRunner::new(Config {
        cases,
        max_shrink_iters: 4096,
        max_global_rejects: 100_000,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&strategy, |v| {
        let (kbd, sim, text) = case(&v);
        cfg.check_produces(&kbd, sim, text)
    }) {
        panic!("{e}");
    }
}

impl std::fmt::Debug for Typing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "({:?}, {:?})", self.sim, self.text)
    }
}

#[test]
#[ignore = "needs ZIPPY_REAL_CFG; RED: a roll can overlap as long as a chord"]
fn zippy_real_cfg_typing_is_literal_spec() {
    run(TYPING_SPEC_EXAMPLES, real_cfg().arb_typing(), 64, |t| {
        (with_min_overlap(&real_cfg().cfg, None), &t.sim, &t.text)
    });
}

#[test]
#[ignore = "needs ZIPPY_REAL_CFG"]
fn zippy_real_cfg_typing_is_literal_now() {
    let cfg = real_cfg();
    let strategy = (cfg.arb_typing(), arb_any_overlap())
        .prop_filter("rolls_into_chord_after_idle", |(t, p)| {
            !cfg.rolls_into_chord_after_idle(t, *p)
        })
        .prop_filter("may_complete_prefix_followup", |(t, _)| {
            !cfg.may_complete_prefix_followup(t)
        });
    run(TYPING_NOW_EXAMPLES, strategy, 256, |(t, p)| {
        (with_min_overlap(&cfg.cfg, *p), &t.sim, &t.text)
    });
}

/// `chord-min-overlap` at its edge: typing just before it, the chord just after it, and
/// also without any release.
#[test]
#[ignore = "needs ZIPPY_REAL_CFG"]
fn zippy_real_cfg_overlap_edge() {
    let cfg = real_cfg();
    let mut runner = TestRunner::new(Config {
        cases: 256,
        max_shrink_iters: 4096,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&cfg.arb_overlap_edge(), |e| {
        let kbd = with_min_overlap(
            &with_taphold_space(&cfg.cfg, e.taphold_space),
            Some(e.percent),
        );
        if let Some(sim) = &e.released_before {
            cfg.check_produces(&kbd, sim, &e.typed)?;
        }
        cfg.check_produces(&kbd, &e.released_after, &e.expanded)?;
        if let Some(sim) = &e.still_held {
            cfg.check_produces(&kbd, sim, &e.expanded)?;
        }
        Ok(())
    }) {
        panic!("{e}");
    }
}

/// Keeping a key of a finished chord or followup held into a prefix chord has no simple
/// text oracle, so these check only that the output stays well formed (and nothing panics).
#[test]
#[ignore = "needs ZIPPY_REAL_CFG"]
fn zippy_real_cfg_held_over_is_well_formed() {
    let cfg = real_cfg();
    let mut runner = TestRunner::new(Config {
        cases: 256,
        max_shrink_iters: 4096,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&(cfg.arb_held_over(), arb_any_overlap()), |(sim, p)| {
        cfg.check_well_formed(&with_min_overlap(&cfg.cfg, p), &sim)
            .map(|_| ())
    }) {
        panic!("{e}");
    }
}

/// No text oracle for arbitrary rolls: only that nothing panics and the output is well formed.
#[test]
#[ignore = "needs ZIPPY_REAL_CFG"]
fn zippy_real_cfg_rolls_are_well_formed() {
    let cfg = real_cfg();
    let mut runner = TestRunner::new(Config {
        cases: 1024,
        max_shrink_iters: 4096,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(
        &(cfg.arb_roll(), arb_any_overlap(), any::<bool>()),
        |(sim, p, taphold_space)| {
            let kbd = with_taphold_space(&cfg.cfg, taphold_space);
            cfg.check_well_formed(&with_min_overlap(&kbd, p), &sim)
                .map(|_| ())
        },
    ) {
        panic!("{e}");
    }
}

#[test]
#[ignore = "needs ZIPPY_REAL_CFG"]
fn zippy_real_cfg_held_over_sweep() {
    let cfg = real_cfg();
    let shapes = cfg.held_over_shapes();
    let failed: Vec<String> = shapes
        .iter()
        .flat_map(|(what, sim)| [None, Some(50)].map(|p| (what, sim, p)))
        .filter_map(|(what, sim, p)| {
            let kbd = with_min_overlap(&cfg.cfg, p);
            std::panic::catch_unwind(|| cfg.check_well_formed(&kbd, sim))
                .map_err(|p| {
                    p.downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| p.downcast_ref::<String>().cloned())
                        .unwrap_or_default()
                })
                .and_then(|r| r.map(|_| ()).map_err(|e| e.to_string()))
                .err()
                .map(|e| format!("{what}, overlap {p:?}: {e}\n  sim: {sim}"))
        })
        .collect();
    println!(
        "held-over shapes swept: {} ({} with a followup held)",
        shapes.len(),
        shapes
            .iter()
            .filter(|(what, _)| what.contains("followup"))
            .count()
    );
    assert!(
        failed.is_empty(),
        "{} failures in {} held-over shapes:\n{}",
        failed.len(),
        shapes.len(),
        failed.join("\n")
    );
}

#[test]
#[ignore = "needs ZIPPY_REAL_CFG"]
fn zippy_real_cfg_chording_expands() {
    run(
        CHORDING_EXAMPLES,
        (
            real_cfg().arb_chording(),
            arb_reached_overlap(),
            any::<bool>(),
        ),
        256,
        |((sim, text), p, taphold_space)| {
            let kbd = with_taphold_space(&real_cfg().cfg, *taphold_space);
            (with_min_overlap(&kbd, *p), sim, text)
        },
    );
}
