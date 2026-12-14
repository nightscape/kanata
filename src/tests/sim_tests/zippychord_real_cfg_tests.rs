//! Typing vs. chording on the user's REAL config (`ZIPPY_REAL_CFG` = path to the
//! `.kbd`; every `*.tsv` beside it is provided as `./<name>`).
//!
//! An executable specification for zippychord's typing/chording separation:
//! - `zippy_real_cfg_typing_is_literal`: typing-shaped input (words, rollover of at
//!   most two keys) yields exactly the typed text, i.e. no chord fires.
//! - `zippy_real_cfg_chording_expands`: chord-shaped input (all keys held at once,
//!   any press order, small spread) yields each chord's output plus the smart space.
//!
//! The observable is the net output key stream, compared against the keys the
//! layer emits for each typed letter, so the OS layout (y/z swap) does not matter.
//! Both are `#[ignore]`d because they need the external config.

use super::kanata_proptest::{
    CHORD_GAP_MS, Cap, GESTURE_IDLE_MS, InvCtx, Timeline, arb_chord_gesture, arb_key_timing,
    capset, chord_timeline, net_keys, run_invariants, timeline_to_sim, typing_timeline,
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
/// `(sim event stream, expected text)`.
const TYPING_EXAMPLES: &[(&str, &str)] = &[
    // shrunk: `le` rolled by 1 ms, 150 ms after the previous press
    (
        "t:500 d:r t:50 u:r t:30 d:h t:50 u:h t:100 d:i t:49 d:f t:1 u:i t:49 u:f t:30 d:␣ t:50 u:␣ t:500",
        "able ",
    ),
    // hardware log of "resources" up to `u`; the rest is typed without rollover
    (
        "t:500 d:k t:113 u:k t:14 d:f t:92 u:f t:44 d:l t:119 d:g t:8 u:l t:65 d:e t:63 u:g \
         t:27 u:e t:55 d:k t:80 u:k t:80 d:a t:80 u:a t:80 d:f t:80 u:f t:80 d:l t:80 u:l \
         t:80 d:␣ t:80 u:␣ t:500",
        "resources ",
    ),
];
const CHORDING_EXAMPLES: &[(&str, &str)] = &[];

struct RealCfg {
    cfg: String,
    files: FxHashMap<String, String>,
    /// Typed char -> physical (defsrc) key name fed to the sim.
    phys: BTreeMap<char, String>,
    /// Typed char -> output key name the layer emits for it.
    out: BTreeMap<char, String>,
    words: Vec<String>,
    /// `(input chars incl. a leading ' ', output)` of every chord the generator uses.
    chords: Vec<(Vec<char>, String)>,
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

    // Roots only (no followup level), without followups of their own, typable keys,
    // and letter/space output: anything else needs modelling the oracle does not do.
    let chords = entries
        .iter()
        .filter(|(i, o)| {
            let keys = i.strip_prefix(' ').unwrap_or(i);
            let mut seen = keys.chars().collect::<Vec<_>>();
            seen.sort_unstable();
            seen.dedup();
            is_word(keys)
                && seen.len() == keys.len()
                && !entries.iter().any(|(j, _)| j.starts_with(&format!("{i} ")))
                && o.chars().all(|c| c.is_ascii_alphabetic() || c == ' ')
        })
        .map(|(i, o)| (i.chars().collect(), o.to_string()))
        .collect();
    RealCfg {
        cfg,
        files,
        phys,
        out,
        words,
        chords,
    }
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

    fn check_produces(&self, sim: &str, expected_text: &str) -> Result<(), TestCaseError> {
        let raw = super::simulate_with_file_content(self.cfg.as_str(), sim, self.files.clone());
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

    fn arb_typing(&'static self) -> impl Strategy<Value = (String, String)> {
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
                let (tl, _) = typing_timeline(&keys, GESTURE_IDLE_MS);
                (timeline_to_sim(tl, GESTURE_IDLE_MS), text)
            })
    }

    fn arb_chording(&'static self) -> impl Strategy<Value = (String, String)> {
        let one = (0..self.chords.len()).prop_flat_map(move |i| {
            (
                Just(i),
                arb_chord_gesture(self.chords[i].0.len()),
                CHORD_GAP_MS,
            )
        });
        prop::collection::vec(one, 1..=4).prop_map(move |seq| {
            let mut tl = Timeline::new();
            let mut text = String::new();
            let mut at = GESTURE_IDLE_MS;
            for (i, gesture, gap) in seq {
                let (input, output) = &self.chords[i];
                let keys: Vec<String> = input.iter().map(|c| self.phys[c].clone()).collect();
                let (part, end) = chord_timeline(&keys, &gesture, at);
                tl.extend(part);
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

fn run(examples: &[(&str, &str)], strategy: impl Strategy<Value = (String, String)>) {
    let cfg = real_cfg();
    let failed: Vec<String> = examples
        .iter()
        .filter_map(|(sim, text)| cfg.check_produces(sim, text).err())
        .map(|e| e.to_string())
        .collect();
    assert!(
        failed.is_empty(),
        "static examples failed:\n{}",
        failed.join("\n")
    );
    let mut runner = TestRunner::new(Config {
        cases: 64,
        max_shrink_iters: 4096,
        failure_persistence: None,
        ..Config::default()
    });
    if let Err(e) = runner.run(&strategy, |(sim, text)| cfg.check_produces(&sim, &text)) {
        panic!("{e}");
    }
}

#[test]
#[ignore = "needs ZIPPY_REAL_CFG"]
fn zippy_real_cfg_typing_is_literal() {
    run(TYPING_EXAMPLES, real_cfg().arb_typing());
}

#[test]
#[ignore = "needs ZIPPY_REAL_CFG"]
fn zippy_real_cfg_chording_expands() {
    run(CHORDING_EXAMPLES, real_cfg().arb_chording());
}
