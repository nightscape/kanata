//! Typing vs. chording on the user's REAL config (`ZIPPY_REAL_CFG` = path to the
//! `.kbd`; every `*.tsv` beside it is provided as `./<name>`).
//!
//! An executable specification for zippychord's typing/chording separation:
//! - `zippy_real_cfg_typing_is_literal_spec`: typing-shaped input (words, rollover of
//!   at most two keys) yields exactly the typed text, i.e. no chord fires. Intentionally
//!   RED: timing alone (idle re-enable + chord deadline) cannot tell a rolled pair after
//!   a pause from a chord; it is the spec for a future co-hold/release detection rule.
//! - `zippy_real_cfg_typing_is_literal_now`: the same, minus the typing streams in which
//!   the current rules allow a chord (`rolls_into_chord_after_idle`,
//!   `may_complete_prefix_followup`).
//! - `zippy_real_cfg_chording_expands`: chord-shaped input (all keys held at once,
//!   any press order, small spread) yields each chord's output plus the smart space,
//!   also when a followup completes a chord (incl. an empty-output prefix chord).
//!
//! The observable is the net output key stream, compared against the keys the
//! layer emits for each typed letter, so the OS layout (y/z swap) does not matter.
//! Both are `#[ignore]`d because they need the external config.

use super::kanata_proptest::{
    CHORD_GAP_MS, Cap, FOLLOWUP_GAP_MS, GESTURE_IDLE_MS, InvCtx, Timeline, arb_chord_gesture,
    arb_key_timing, capset, chord_timeline, net_keys, run_invariants, timeline_to_sim,
    typing_timeline, typing_times,
};
use proptest::prelude::*;
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use rustc_hash::FxHashMap;
use std::collections::BTreeMap;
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
    // A followup line also defines its root; without a line of its own that root is a
    // prefix chord with empty output.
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
                    .find(|(i, _)| *i == r)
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
    /// deadline may form a main chord under today's rules.
    fn rolls_into_chord_after_idle(&self, t: &Typing) -> bool {
        (0..t.times.len() - 1).any(|i| {
            self.idle_before(t, i)
                && t.times[i + 1].0 - t.times[i].0 <= self.chord_deadline + TIMER_MARGIN_MS
        })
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
        let ctx = InvCtx {
            events: &raw,
            quiescent: true,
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
    case: impl Fn(&T) -> (&str, &str),
) {
    let cfg = real_cfg();
    let failed: Vec<String> = examples
        .iter()
        .filter_map(|(sim, text)| {
            cfg.check_produces(&with_recorded_timers(&cfg.cfg), sim, text)
                .err()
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
        let (sim, text) = case(&v);
        cfg.check_produces(&cfg.cfg, sim, text)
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
#[ignore = "needs ZIPPY_REAL_CFG; RED until chords are told from typing by more than timing"]
fn zippy_real_cfg_typing_is_literal_spec() {
    run(TYPING_SPEC_EXAMPLES, real_cfg().arb_typing(), 64, |t| {
        (&t.sim, &t.text)
    });
}

#[test]
#[ignore = "needs ZIPPY_REAL_CFG"]
fn zippy_real_cfg_typing_is_literal_now() {
    let cfg = real_cfg();
    let strategy = cfg
        .arb_typing()
        .prop_filter("rolls_into_chord_after_idle", |t| {
            !cfg.rolls_into_chord_after_idle(t)
        })
        .prop_filter("may_complete_prefix_followup", |t| {
            !cfg.may_complete_prefix_followup(t)
        });
    run(TYPING_NOW_EXAMPLES, strategy, 256, |t| (&t.sim, &t.text));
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
    if let Err(e) = runner.run(&cfg.arb_held_over(), |sim| {
        cfg.check_well_formed(&cfg.cfg, &sim).map(|_| ())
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
    if let Err(e) = runner.run(&cfg.arb_roll(), |sim| {
        cfg.check_well_formed(&cfg.cfg, &sim).map(|_| ())
    }) {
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
        .filter_map(|(what, sim)| {
            std::panic::catch_unwind(|| cfg.check_well_formed(&cfg.cfg, sim))
                .map_err(|p| {
                    p.downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| p.downcast_ref::<String>().cloned())
                        .unwrap_or_default()
                })
                .and_then(|r| r.map(|_| ()).map_err(|e| e.to_string()))
                .err()
                .map(|e| format!("{what}: {e}\n  sim: {sim}"))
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
        "{} of {} held-over shapes failed:\n{}",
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
        real_cfg().arb_chording(),
        256,
        |(sim, text)| (sim, text),
    );
}
